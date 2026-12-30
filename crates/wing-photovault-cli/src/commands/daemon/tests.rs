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
        resumable: true,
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

#[test]
fn subscriber_loop_waits_for_shutdown_event_across_heartbeats_after_shutdown_flag() {
    let unique_catalog = format!(
        "wingpv-daemon-sub-drain-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let endpoint = IpcEndpoint::for_catalog_path(&unique_catalog);
    let listener = IpcListener::bind(&endpoint).expect("bind local IPC endpoint");

    let status = DaemonStatus {
        protocol_version: IPC_PROTOCOL_VERSION,
        pid: std::process::id(),
        catalog_path: "cat.db".to_string(),
        host_id: "host-1".to_string(),
        endpoint: endpoint.display().to_string(),
        uptime_ms: 0,
        ticks: 0,
        in_flight_workers: 0,
        active_jobs: 0,
        queued_jobs: 0,
        preempted_jobs: 0,
        subscribers: 0,
        idle: true,
    };
    let hub = Arc::new(Mutex::new(SubscriberHub::new(status)));
    let active_subscribers = Arc::new((Mutex::new(0usize), Condvar::new()));

    let server_hub = Arc::clone(&hub);
    let server_subs = Arc::clone(&active_subscribers);
    let server = thread::spawn(move || {
        let mut stream = listener.accept().expect("accept subscriber");
        let _drain_guard = SubscriberDrainGuard::enter(&server_subs);
        let (sub_id, initial_chunks, rx) = server_hub
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subscribe()
            .expect("subscribe");
        let _sub_guard = SubscriberGuard {
            hub: Arc::clone(&server_hub),
            sub_id,
        };
        for chunk in &initial_chunks {
            write_json_line_with_timeout(&mut stream, chunk, IPC_WRITE_TIMEOUT)
                .expect("write initial snapshot");
        }
        run_subscriber_loop(
            &mut stream,
            &server_hub,
            rx,
            Duration::from_millis(40),
            IPC_WRITE_TIMEOUT,
        );
    });

    let client = IpcStream::connect(&endpoint).expect("connect subscriber");
    let mut reader = BufReader::new(client);

    // Wait until the initial Snapshot is received so the subscriber is registered in the hub.
    let first_line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
        .expect("read initial snapshot")
        .expect("non-eof");
    let first_evt: DaemonEvent = serde_json::from_str(&first_line).expect("parse snapshot");
    assert!(matches!(first_evt, DaemonEvent::Snapshot { done: true, .. }));

    // Simulate a delayed main-loop shutdown (> 3x the 40ms heartbeat interval).
    thread::sleep(Duration::from_millis(150));
    hub.lock()
        .unwrap_or_else(|e| e.into_inner())
        .broadcast_shutdown();

    assert!(
        wait_for_subscribers_drain(&active_subscribers, Duration::from_secs(2)),
        "subscriber must drain cleanly after Shutdown event"
    );
    server.join().expect("server thread panicked");

    let mut heartbeats = 0usize;
    let mut saw_shutdown = false;
    while let Some(line) = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES).expect("read event") {
        let evt: DaemonEvent = serde_json::from_str(&line).expect("parse event");
        match evt {
            DaemonEvent::Heartbeat { .. } => heartbeats += 1,
            DaemonEvent::Shutdown { .. } => {
                saw_shutdown = true;
                break;
            }
            other => panic!("unexpected event during shutdown drain: {other:?}"),
        }
    }
    assert!(
        heartbeats >= 1,
        "expected at least one heartbeat before Shutdown, got {heartbeats}"
    );
    assert!(
        saw_shutdown,
        "expected DaemonEvent::Shutdown instead of premature EOF"
    );
}
