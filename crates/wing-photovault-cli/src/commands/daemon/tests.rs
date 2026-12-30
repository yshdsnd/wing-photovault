use super::*;

fn sample_job(id: &str, state: &str, done: u64) -> DaemonJobSummary {
    DaemonJobSummary {
        job_id: id.to_string(),
        op_type: "scan".to_string(),
        state: state.to_string(),
        pause_reason: None,
        priority: "normal".to_string(),
        phase: None,
        progress_done: done,
        progress_total: Some(10),
        progress_unit: Some("files".to_string()),
        bytes_done: done * 100,
        bytes_total: Some(1000),
        rate_bps: None,
        eta_secs: None,
        message: None,
        error_code: None,
        created_at: 100,
        updated_at: 100 + done as i64,
        started_at: None,
        finished_at: None,
    }
}

#[test]
fn subscriber_hub_emits_snapshot_upsert_remove_and_shutdown_in_order() {
    let status = DaemonStatus {
        protocol_version: IPC_PROTOCOL_VERSION,
        pid: 1234,
        catalog_path: "cat.db".to_string(),
        host_id: "host-1".to_string(),
        endpoint: "pipe".to_string(),
        uptime_ms: 0,
        ticks: 0,
        in_flight_workers: 0,
        active_jobs: 0,
        queued_jobs: 0,
        preempted_jobs: 0,
        subscribers: 0,
        idle: true,
    };
    let mut hub = SubscriberHub::new(status.clone());
    let (sub_id, init_chunks, rx) = hub.subscribe().expect("subscribe");
    assert_eq!(init_chunks.len(), 1);
    assert_eq!(
        init_chunks[0],
        DaemonEvent::Snapshot {
            protocol_version: IPC_PROTOCOL_VERSION,
            seq: 0,
            chunk_index: 0,
            chunk_count: 1,
            done: true,
            jobs: vec![],
        }
    );
    assert_eq!(hub.subscriber_count(), 1);

    let mut snap1 = BTreeMap::new();
    snap1.insert("j1".to_string(), sample_job("j1", "queued", 0));
    hub.apply_snapshot(snap1, status.clone());
    assert!(matches!(
        rx.try_recv().unwrap(),
        DaemonEvent::Upsert { seq: 1, job } if job.job_id == "j1" && job.state == "queued"
    ));

    // Unchanged snapshot emits no extra delta events.
    let mut snap1_dup = BTreeMap::new();
    snap1_dup.insert("j1".to_string(), sample_job("j1", "queued", 0));
    hub.apply_snapshot(snap1_dup, status.clone());
    assert!(rx.try_recv().is_err());

    // Progress update emits Upsert; removal emits Remove.
    let mut snap2 = BTreeMap::new();
    snap2.insert("j1".to_string(), sample_job("j1", "running", 5));
    hub.apply_snapshot(snap2, status.clone());
    assert!(matches!(
        rx.try_recv().unwrap(),
        DaemonEvent::Upsert { seq: 2, job } if job.progress_done == 5
    ));

    hub.apply_snapshot(BTreeMap::new(), status);
    assert!(matches!(
        rx.try_recv().unwrap(),
        DaemonEvent::Remove { seq: 3, job_id } if job_id == "j1"
    ));

    hub.unsubscribe(sub_id);
    assert_eq!(hub.subscriber_count(), 0);
}
