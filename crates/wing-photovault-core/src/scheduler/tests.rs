use std::path::PathBuf;

use super::*;
use crate::config::StorageConfig;
use crate::model::{AccessMode, BackupMode, StorageTier};

fn res(kind: SchedulerResourceKind, id: &str, mode: LockMode) -> SchedulerResource {
    SchedulerResource {
        kind,
        id: id.to_string(),
        mode,
    }
}

fn job(
    job_id: &str,
    op_type: &str,
    priority: SchedulerPriority,
    created_at: i64,
    resources: Vec<SchedulerResource>,
) -> ScheduledJobView {
    ScheduledJobView {
        job_id: job_id.to_string(),
        op_type: op_type.to_string(),
        priority,
        preemptible: is_op_preemptible(op_type),
        created_at,
        resources,
        is_draining: false,
    }
}

fn mk_storage(id: &str, media: MediaType, io_group: Option<&str>) -> StorageConfig {
    StorageConfig {
        id: id.to_string(),
        root: PathBuf::from(format!("/mnt/{id}")),
        media,
        tier: StorageTier::Archive,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: io_group.map(str::to_string),
        exclude_paths: vec![],
        remote_scan: None,
    }
}

#[test]
fn preemptible_classification_fails_closed() {
    assert!(is_op_preemptible("scan"));
    assert!(is_op_preemptible("verify"));
    assert!(is_op_preemptible("backup"));
    assert!(!is_op_preemptible("import"));
    assert!(!is_op_preemptible("move"));
    assert!(!is_op_preemptible("backup-restore"));
    assert!(!is_op_preemptible("archive-evict"));
    assert!(!is_op_preemptible("db-restore"));
    assert!(!is_op_preemptible("unknown-future-op"));
}

#[test]
fn verify_on_hdd_and_import_on_nvme_run_concurrently() {
    let cfg = Config {
        storages: vec![
            mk_storage("hdd1", MediaType::Hdd, None),
            mk_storage("nvme1", MediaType::Nvme, None),
        ],
        ..Default::default()
    };
    let verify_res = expand_resources_with_io_groups(
        &cfg,
        &[
            res(SchedulerResourceKind::Catalog, "catalog", LockMode::Shared),
            res(SchedulerResourceKind::Storage, "hdd1", LockMode::Shared),
        ],
    );
    let import_res = expand_resources_with_io_groups(
        &cfg,
        &[
            res(SchedulerResourceKind::Catalog, "catalog", LockMode::Shared),
            res(SchedulerResourceKind::Storage, "nvme1", LockMode::Exclusive),
        ],
    );

    let active = vec![job("verify-1", "verify", SchedulerPriority::Low, 1, verify_res)];
    let queued = vec![job("import-1", "import", SchedulerPriority::High, 2, import_res)];

    let decision = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active, &queued, &[]);
    assert_eq!(decision.dispatch_job_ids, vec!["import-1"]);
    assert!(decision.preempt_job_ids.is_empty());
}

#[test]
fn different_storages_sharing_hdd_io_group_are_serialized() {
    let cfg = Config {
        storages: vec![
            mk_storage("hdd_part1", MediaType::Hdd, Some("disk-a")),
            mk_storage("hdd_part2", MediaType::Hdd, Some("disk-a")),
        ],
        ..Default::default()
    };
    let r1 = expand_resources_with_io_groups(
        &cfg,
        &[res(SchedulerResourceKind::Storage, "hdd_part1", LockMode::Shared)],
    );
    let r2 = expand_resources_with_io_groups(
        &cfg,
        &[res(SchedulerResourceKind::Storage, "hdd_part2", LockMode::Shared)],
    );
    assert!(resources_conflict(&r1, &r2));

    let decision = evaluate_schedule(
        &SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() },
        &[job("v1", "verify", SchedulerPriority::Low, 1, r1)],
        &[job("v2", "verify", SchedulerPriority::Low, 2, r2)],
        &[],
    );
    assert!(decision.dispatch_job_ids.is_empty());
    assert!(decision.preempt_job_ids.is_empty());
}

#[test]
fn ssd_shared_reads_do_not_conflict_on_io_group() {
    let cfg = Config {
        storages: vec![
            mk_storage("nvme_a", MediaType::Nvme, Some("nvme0")),
            mk_storage("nvme_b", MediaType::Nvme, Some("nvme0")),
        ],
        ..Default::default()
    };
    let r1 = expand_resources_with_io_groups(
        &cfg,
        &[res(SchedulerResourceKind::Storage, "nvme_a", LockMode::Shared)],
    );
    let r2 = expand_resources_with_io_groups(
        &cfg,
        &[res(SchedulerResourceKind::Storage, "nvme_b", LockMode::Shared)],
    );
    assert!(!resources_conflict(&r1, &r2));
}

#[test]
fn priority_ordering_and_fifo_tie_break() {
    let decision = evaluate_schedule(
        &SchedulerConfig { max_concurrent_jobs: 4, ..Default::default() },
        &[],
        &[
            job("low-1", "scan", SchedulerPriority::Low, 1, vec![]),
            job("normal-2", "backup", SchedulerPriority::Normal, 3, vec![]),
            job("high-2", "import", SchedulerPriority::High, 5, vec![]),
            job("high-1", "import", SchedulerPriority::High, 2, vec![]),
            job("normal-1", "backup", SchedulerPriority::Normal, 1, vec![]),
        ],
        &[],
    );
    assert_eq!(
        decision.dispatch_job_ids,
        vec!["high-1", "high-2", "normal-1", "normal-2"]
    );
}

#[test]
fn high_priority_preempts_conflicting_low_and_blocks_priority_inversion() {
    let hdd_shared = vec![
        res(SchedulerResourceKind::Storage, "hdd1", LockMode::Shared),
        res(SchedulerResourceKind::IoGroup, "hdd1", LockMode::Exclusive),
    ];
    let hdd_excl = vec![
        res(SchedulerResourceKind::Storage, "hdd1", LockMode::Exclusive),
        res(SchedulerResourceKind::IoGroup, "hdd1", LockMode::Exclusive),
    ];
    let active = vec![job("verify-low", "verify", SchedulerPriority::Low, 1, hdd_shared.clone())];
    let queued = vec![
        job("import-high", "import", SchedulerPriority::High, 2, hdd_excl),
        job("scan-normal", "scan", SchedulerPriority::Normal, 3, hdd_shared),
    ];

    let decision = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active, &queued, &[]);
    assert!(decision.dispatch_job_ids.is_empty());
    assert_eq!(decision.preempt_job_ids, vec!["verify-low"]);

    // Already-draining job must not emit duplicate preemption request.
    let mut draining = active.clone();
    draining[0].is_draining = true;
    let d2 = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &draining, &queued, &[]);
    assert!(d2.preempt_job_ids.is_empty());
}

#[test]
fn non_preemptible_active_job_is_never_preempted() {
    let hdd_excl = vec![res(SchedulerResourceKind::Storage, "hdd1", LockMode::Exclusive)];
    let active = vec![job("move-normal", "move", SchedulerPriority::Normal, 1, hdd_excl.clone())];
    let queued = vec![job("import-high", "import", SchedulerPriority::High, 2, hdd_excl)];

    let decision = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active, &queued, &[]);
    assert!(decision.dispatch_job_ids.is_empty());
    assert!(decision.preempt_job_ids.is_empty());
}

#[test]
fn max_concurrent_cap_preempts_lowest_priority_preemptible_victim() {
    let active = vec![
        job(
            "scan-low-old",
            "scan",
            SchedulerPriority::Low,
            1,
            vec![res(SchedulerResourceKind::Storage, "s1", LockMode::Exclusive)],
        ),
        job(
            "verify-low-new",
            "verify",
            SchedulerPriority::Low,
            2,
            vec![res(SchedulerResourceKind::Storage, "s2", LockMode::Shared)],
        ),
    ];
    let queued = vec![job(
        "import-high",
        "import",
        SchedulerPriority::High,
        3,
        vec![res(SchedulerResourceKind::Storage, "s3", LockMode::Exclusive)],
    )];

    let decision = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active, &queued, &[]);
    assert!(decision.dispatch_job_ids.is_empty());
    // Tie on Low priority picks newest created_at (verify-low-new).
    assert_eq!(decision.preempt_job_ids, vec!["verify-low-new"]);
}

#[test]
fn paused_preempted_requeues_only_when_no_conflict_with_active_or_higher_queued() {
    let hdd_shared = vec![res(SchedulerResourceKind::Storage, "hdd1", LockMode::Shared)];
    let hdd_excl = vec![res(SchedulerResourceKind::Storage, "hdd1", LockMode::Exclusive)];
    let paused = vec![job("verify-paused", "verify", SchedulerPriority::Low, 1, hdd_shared)];

    // Held while High job is active on hdd1.
    let d_active = evaluate_schedule(
        &SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() },
        &[job("import-high", "import", SchedulerPriority::High, 2, hdd_excl.clone())],
        &[],
        &paused,
    );
    assert!(d_active.requeue_preempted_job_ids.is_empty());

    // Held while High job is waiting on hdd1 (e.g. blocked behind non-preemptible or cap).
    let d_queued = evaluate_schedule(
        &SchedulerConfig { max_concurrent_jobs: 1, ..Default::default() },
        &[job("move-other", "move", SchedulerPriority::Normal, 1, vec![])],
        &[job("import-high", "import", SchedulerPriority::High, 2, hdd_excl)],
        &paused,
    );
    assert!(d_queued.requeue_preempted_job_ids.is_empty());

    // Requeued once conflicting High job is gone.
    let d_clear = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &[], &[], &paused);
    assert_eq!(d_clear.requeue_preempted_job_ids, vec!["verify-paused"]);
}

#[test]
fn draining_active_slot_prevents_preempting_second_worker_for_one_high_job() {
    let active_1 = vec![
        job(
            "low-a",
            "scan",
            SchedulerPriority::Low,
            1,
            vec![res(SchedulerResourceKind::Storage, "s1", LockMode::Exclusive)],
        ),
        job(
            "low-b",
            "verify",
            SchedulerPriority::Low,
            2,
            vec![res(SchedulerResourceKind::Storage, "s2", LockMode::Shared)],
        ),
    ];
    let queued = vec![job(
        "high-c",
        "import",
        SchedulerPriority::High,
        3,
        vec![res(SchedulerResourceKind::Storage, "s3", LockMode::Exclusive)],
    )];

    let d1 = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active_1, &queued, &[]);
    assert!(d1.dispatch_job_ids.is_empty());
    assert_eq!(d1.preempt_job_ids, vec!["low-b"]);

    // On the next tick while low-b is still draining, low-a must NOT be preempted.
    let mut active_2 = active_1;
    active_2[1].is_draining = true;
    let d2 = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active_2, &queued, &[]);
    assert!(d2.dispatch_job_ids.is_empty());
    assert!(d2.preempt_job_ids.is_empty());
}

#[test]
fn mutually_conflicting_high_jobs_preempt_only_one_slot() {
    let active = vec![
        job(
            "low-a",
            "scan",
            SchedulerPriority::Low,
            1,
            vec![res(SchedulerResourceKind::Storage, "s1", LockMode::Exclusive)],
        ),
        job(
            "low-b",
            "verify",
            SchedulerPriority::Low,
            2,
            vec![res(SchedulerResourceKind::Storage, "s2", LockMode::Shared)],
        ),
    ];
    let queued = vec![
        job(
            "high-1",
            "import",
            SchedulerPriority::High,
            3,
            vec![res(SchedulerResourceKind::Storage, "s3", LockMode::Exclusive)],
        ),
        job(
            "high-2",
            "import",
            SchedulerPriority::High,
            4,
            vec![res(SchedulerResourceKind::Storage, "s3", LockMode::Exclusive)],
        ),
    ];

    let decision = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active, &queued, &[]);
    assert!(decision.dispatch_job_ids.is_empty());
    assert_eq!(
        decision.preempt_job_ids,
        vec!["low-b"],
        "only one slot may be preempted because high-1 and high-2 conflict on s3"
    );
}

#[test]
fn same_priority_later_shared_reader_cannot_starve_earlier_exclusive_writer() {
    let ssd_shared = vec![res(SchedulerResourceKind::Storage, "ssd1", LockMode::Shared)];
    let ssd_excl = vec![res(SchedulerResourceKind::Storage, "ssd1", LockMode::Exclusive)];

    let active = vec![job("reader-0", "verify", SchedulerPriority::Normal, 1, ssd_shared.clone())];
    let queued = vec![
        job("writer-1", "backup", SchedulerPriority::Normal, 2, ssd_excl),
        job("reader-2", "verify", SchedulerPriority::Normal, 3, ssd_shared),
    ];

    let decision = evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 2, ..Default::default() }, &active, &queued, &[]);
    assert!(
        decision.dispatch_job_ids.is_empty(),
        "later same-priority reader must not bypass earlier conflicting writer"
    );
}

#[test]
fn transitive_reservation_blocks_low_priority_dispatch_and_requeue() {
    let x = res(SchedulerResourceKind::Storage, "x", LockMode::Exclusive);
    let y = res(SchedulerResourceKind::Storage, "y", LockMode::Exclusive);
    let z = res(SchedulerResourceKind::Storage, "z", LockMode::Exclusive);

    let active = vec![job("move-x", "move", SchedulerPriority::Normal, 1, vec![x.clone()])];
    let queued = vec![
        job("high-xy", "import", SchedulerPriority::High, 2, vec![x, y.clone()]),
        job("normal-yz", "move", SchedulerPriority::Normal, 3, vec![y, z.clone()]),
        job("low-z", "scan", SchedulerPriority::Low, 4, vec![z.clone()]),
    ];
    let paused = vec![job("paused-low-z", "verify", SchedulerPriority::Low, 0, vec![z])];

    let decision =
        evaluate_schedule(&SchedulerConfig { max_concurrent_jobs: 4, ..Default::default() }, &active, &queued, &paused);
    assert!(
        decision.dispatch_job_ids.is_empty(),
        "low-z must not bypass normal-yz which is transitively blocked by high-xy"
    );
    assert!(
        decision.requeue_preempted_job_ids.is_empty(),
        "paused-low-z must not auto-requeue while normal-yz transitively reserves z"
    );
}

#[test]
fn preempted_higher_priority_job_is_requeued_before_lower_priority_queued_job() {
    let x = res(SchedulerResourceKind::Storage, "x", LockMode::Exclusive);
    let paused = vec![job("backup-normal", "backup", SchedulerPriority::Normal, 1, vec![x.clone()])];
    let queued = vec![job("scan-low", "scan", SchedulerPriority::Low, 3, vec![x])];
    let cfg = SchedulerConfig {
        max_concurrent_jobs: 2,
        max_queued_jobs: 10,
    };

    // Tick 1: backup-normal must be requeued and reserve X so scan-low cannot jump ahead.
    let d1 = evaluate_schedule(&cfg, &[], &queued, &paused);
    assert_eq!(d1.requeue_preempted_job_ids, vec!["backup-normal"]);
    assert!(
        d1.dispatch_job_ids.is_empty(),
        "low-priority scan must not dispatch ahead of higher-priority preempted backup"
    );

    // Tick 2: once backup-normal is back in queued, it dispatches first.
    let mut queued_after = paused;
    queued_after.extend(queued);
    let d2 = evaluate_schedule(&cfg, &[], &queued_after, &[]);
    assert_eq!(d2.dispatch_job_ids, vec!["backup-normal"]);
}

#[test]
fn full_queue_does_not_deadlock_queued_job_behind_paused_preempted() {
    let x = res(SchedulerResourceKind::Storage, "x", LockMode::Exclusive);
    let paused = vec![job("backup-normal", "backup", SchedulerPriority::Normal, 1, vec![x.clone()])];
    let queued = vec![job("scan-low", "scan", SchedulerPriority::Low, 3, vec![x])];
    let cfg = SchedulerConfig {
        max_concurrent_jobs: 2,
        max_queued_jobs: 1,
    };

    // Queue is already full (1/1): backup-normal cannot be requeued now, so it must not block scan-low.
    let d = evaluate_schedule(&cfg, &[], &queued, &paused);
    assert!(d.requeue_preempted_job_ids.is_empty());
    assert_eq!(d.dispatch_job_ids, vec!["scan-low"]);
}

#[test]
fn requeued_preempted_job_reserves_execution_slot_against_lower_priority_independent_job() {
    let x = res(SchedulerResourceKind::Storage, "x", LockMode::Exclusive);
    let y = res(SchedulerResourceKind::Storage, "y", LockMode::Exclusive);
    let paused = vec![job("backup-x", "backup", SchedulerPriority::Normal, 1, vec![x])];
    let queued = vec![job("scan-y", "scan", SchedulerPriority::Low, 2, vec![y])];

    // With max_concurrent_jobs = 1, backup-x reserves the single execution slot so scan-y waits.
    let d1 = evaluate_schedule(
        &SchedulerConfig {
            max_concurrent_jobs: 1,
            max_queued_jobs: 10,
        },
        &[],
        &queued,
        &paused,
    );
    assert_eq!(d1.requeue_preempted_job_ids, vec!["backup-x"]);
    assert!(
        d1.dispatch_job_ids.is_empty(),
        "independent low-priority scan must not take the only execution slot reserved for requeued backup"
    );

    // With max_concurrent_jobs = 2, the independent scan-y can run alongside the reserved slot.
    let d2 = evaluate_schedule(
        &SchedulerConfig {
            max_concurrent_jobs: 2,
            max_queued_jobs: 10,
        },
        &[],
        &queued,
        &paused,
    );
    assert_eq!(d2.requeue_preempted_job_ids, vec!["backup-x"]);
    assert_eq!(d2.dispatch_job_ids, vec!["scan-y"]);
}

#[test]
fn active_conflicting_paused_preempted_reserves_resource_against_later_readers() {
    let ssd_shared = res(SchedulerResourceKind::Storage, "ssd", LockMode::Shared);
    let ssd_excl = res(SchedulerResourceKind::Storage, "ssd", LockMode::Exclusive);

    let active = vec![job(
        "verify-active",
        "verify",
        SchedulerPriority::Low,
        1,
        vec![ssd_shared.clone()],
    )];
    let paused = vec![job(
        "backup-paused",
        "backup",
        SchedulerPriority::Normal,
        2,
        vec![ssd_excl],
    )];
    let queued = vec![job(
        "verify-new",
        "verify",
        SchedulerPriority::Low,
        3,
        vec![ssd_shared],
    )];

    // Queue has headroom: backup-paused reserves ssd so verify-new cannot starve it.
    let d_headroom = evaluate_schedule(
        &SchedulerConfig {
            max_concurrent_jobs: 2,
            max_queued_jobs: 10,
        },
        &active,
        &queued,
        &paused,
    );
    assert!(d_headroom.requeue_preempted_job_ids.is_empty());
    assert!(
        d_headroom.dispatch_job_ids.is_empty(),
        "later shared reader must not bypass higher-priority paused exclusive backup"
    );

    // Queue full (1/1): verify-new is allowed to proceed to avoid deadlock.
    let d_full = evaluate_schedule(
        &SchedulerConfig {
            max_concurrent_jobs: 2,
            max_queued_jobs: 1,
        },
        &active,
        &queued,
        &paused,
    );
    assert!(d_full.requeue_preempted_job_ids.is_empty());
    assert_eq!(d_full.dispatch_job_ids, vec!["verify-new"]);
}
