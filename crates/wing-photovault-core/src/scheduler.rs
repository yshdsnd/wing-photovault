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
    pub max_queued_jobs: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_concurrent_jobs: 2,
            max_queued_jobs: 10,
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
/// - Dispatches strictly in `(priority DESC, created_at ASC, job_id ASC)` order across both
///   `Queued` and eligible `Paused(Preempted)` jobs (respecting `max_queued_jobs` headroom so a
///   full queue never deadlocks waiting jobs).
/// - Respects `max_concurrent_jobs` (clamped to `>= 1`).
/// - Prevents starvation / priority inversion via transitive resource reservations across both
///   higher-priority and earlier same-priority waiting jobs (including newly requeued jobs).
/// - Accounts for draining / already-preempted slots so waiting jobs never preempt more workers
///   than can actually run concurrently after preemption finishes.
/// - Preempts only non-draining active jobs with strictly lower priority and `preemptible == true`.
pub fn evaluate_schedule(
    cfg: &SchedulerConfig,
    active: &[ScheduledJobView],
    queued: &[ScheduledJobView],
    paused_preempted: &[ScheduledJobView],
) -> SchedulerDecision {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CandidateKind {
        Queued,
        PausedPreempted,
    }

    let max_concurrent = cfg.max_concurrent_jobs.max(1);
    let max_queued = cfg.max_queued_jobs.max(1);
    let mut remaining_requeue_slots = max_queued.saturating_sub(queued.len());
    let mut decision = SchedulerDecision::default();

    let mut candidates: Vec<(CandidateKind, &ScheduledJobView)> =
        Vec::with_capacity(queued.len() + paused_preempted.len());
    for q in queued {
        candidates.push((CandidateKind::Queued, q));
    }
    for p in paused_preempted {
        candidates.push((CandidateKind::PausedPreempted, p));
    }
    candidates.sort_by(|(_, a), (_, b)| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.job_id.cmp(&b.job_id))
    });

    let active_ids: BTreeSet<&str> = active.iter().map(|j| j.job_id.as_str()).collect();
    let mut simulated_active: Vec<&ScheduledJobView> = active.iter().collect();
    let mut reserved_waiting: Vec<&ScheduledJobView> = Vec::new();
    let mut preempt_set: BTreeSet<String> = BTreeSet::new();
    let mut draining_or_preempted: usize = active.iter().filter(|a| a.is_draining).count();
    let mut future_reserved_slots: usize = 0;
    let mut requeued_slot_reservations: usize = 0;

    for (kind, q) in candidates {
        if kind == CandidateKind::PausedPreempted {
            // Avoid deadlocking queued jobs when no queue headroom exists for re-queueing.
            if remaining_requeue_slots == 0 {
                continue;
            }
            let conflicts_active = simulated_active
                .iter()
                .any(|a| resources_conflict(&q.resources, &a.resources));
            let conflicts_waiter = reserved_waiting
                .iter()
                .any(|w| resources_conflict(&q.resources, &w.resources));
            if conflicts_active || conflicts_waiter {
                // Queue has headroom: still reserve this waiting job's resources so later
                // lower-priority queued jobs (e.g. new Shared readers) cannot starve it.
                reserved_waiting.push(q);
                continue;
            }
            decision.requeue_preempted_job_ids.push(q.job_id.clone());
            remaining_requeue_slots -= 1;
            // Reserve both resources and (if available) an execution slot so lower-priority or
            // later same-priority queued jobs cannot bypass or immediately preempt it.
            reserved_waiting.push(q);
            if simulated_active.len() + requeued_slot_reservations < max_concurrent {
                requeued_slot_reservations += 1;
            }
            continue;
        }

        // Reserve transitively against ALL earlier waiting jobs (both higher priority and earlier
        // same-priority FIFO jobs) so readers cannot starve writers and blocked mid-priority jobs
        // still reserve their resources against lower-priority jobs.
        let blocked_by_earlier_waiter = reserved_waiting
            .iter()
            .any(|w| resources_conflict(&w.resources, &q.resources));
        if blocked_by_earlier_waiter {
            reserved_waiting.push(q);
            continue;
        }

        let conflicts: Vec<&ScheduledJobView> = simulated_active
            .iter()
            .copied()
            .filter(|a| resources_conflict(&a.resources, &q.resources))
            .collect();

        if conflicts.is_empty() {
            if simulated_active.len() + requeued_slot_reservations < max_concurrent {
                decision.dispatch_job_ids.push(q.job_id.clone());
                simulated_active.push(q);
            } else {
                // At concurrency cap: account for draining / already-preempted and requeued
                // reserved slots before asking another active worker to stop.
                let future_live_slots = simulated_active
                    .len()
                    .saturating_sub(draining_or_preempted)
                    + requeued_slot_reservations
                    + future_reserved_slots;
                if future_live_slots < max_concurrent {
                    future_reserved_slots += 1;
                } else {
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
                        draining_or_preempted += 1;
                        future_reserved_slots += 1;
                    }
                }
                reserved_waiting.push(q);
            }
        } else {
            let can_preempt_all = conflicts.iter().all(|a| {
                active_ids.contains(a.job_id.as_str()) && a.preemptible && a.priority < q.priority
            });
            if can_preempt_all {
                for a in conflicts {
                    if !a.is_draining && preempt_set.insert(a.job_id.clone()) {
                        decision.preempt_job_ids.push(a.job_id.clone());
                        draining_or_preempted += 1;
                    }
                }
                future_reserved_slots += 1;
            }
            reserved_waiting.push(q);
        }
    }

    decision
}

#[cfg(test)]
mod tests;
