use super::*;
use std::io::Cursor;
use std::thread;

fn make_summary(id: &str, msg: &str) -> DaemonJobSummary {
    DaemonJobSummary {
        job_id: id.to_string(),
        op_type: "scan".to_string(),
        state: "completed".to_string(),
        pause_reason: None,
        priority: "normal".to_string(),
        phase: Some("scanning:ssd_hot".to_string()),
        progress_done: 10,
        progress_total: Some(10),
        progress_unit: Some("files".to_string()),
        bytes_done: 1024,
        bytes_total: Some(1024),
        rate_bps: Some(512),
        eta_secs: Some(0),
        message: Some(msg.to_string()),
        error_code: None,
        created_at: 100,
        updated_at: 200,
        started_at: Some(110),
        finished_at: Some(200),
    }
}

#[test]
fn ipc_endpoint_is_deterministic_and_distinct_per_catalog() {
    let a1 = IpcEndpoint::for_catalog_path(r"C:\vault-a\wing-photovault.db");
    let a2 = IpcEndpoint::for_catalog_path(r"C:\vault-a\wing-photovault.db");
    let b = IpcEndpoint::for_catalog_path(r"C:\vault-b\wing-photovault.db");
    assert_eq!(a1, a2);
    assert_ne!(a1.tag(), b.tag());
    assert_ne!(a1.display(), b.display());
}

#[test]
fn bounded_line_reader_enforces_max_size_and_utf8() {
    let ok_data = b"{\"op\":\"status\"}\n";
    let mut reader = BufReader::new(Cursor::new(ok_data));
    assert_eq!(
        read_bounded_line(&mut reader, 64).unwrap().as_deref(),
        Some("{\"op\":\"status\"}")
    );
    assert_eq!(read_bounded_line(&mut reader, 64).unwrap(), None);

    let too_long = vec![b'a'; 128];
    let mut reader_long = BufReader::new(Cursor::new(too_long));
    let err = read_bounded_line(&mut reader_long, 32).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn compact_chunk_and_bounded_snapshot_fit_within_frame_limit() {
    // 1. Single huge summary (100 KiB message, incl. multi-byte UTF-8) compacts cleanly.
    let huge_msg = "あ".repeat(40_000);
    let compact = make_summary("huge", &huge_msg).compact_for_ipc();
    assert!(compact.message.as_deref().unwrap().len() <= MAX_MESSAGE_BYTES);
    assert!(compact.message.as_deref().unwrap().ends_with("..."));

    // 2. 100 jobs each with 400-byte message stay within MAX_IPC_LINE_BYTES across chunked events.
    let msg_400 = "x".repeat(400);
    let jobs: Vec<DaemonJobSummary> = (0..100)
        .map(|i| make_summary(&format!("job-{i:03}"), &msg_400))
        .collect();
    let chunks = chunk_snapshot_events(42, &jobs, MAX_IPC_LINE_BYTES);
    assert!(!chunks.is_empty());
    let mut total_seen = 0usize;
    for (idx, evt) in chunks.iter().enumerate() {
        let encoded = serde_json::to_vec(evt).unwrap();
        assert!(
            encoded.len() < MAX_IPC_LINE_BYTES,
            "chunk {idx} exceeded max line size: {}",
            encoded.len() + 1
        );
        match evt {
            DaemonEvent::Snapshot {
                seq,
                chunk_index,
                chunk_count,
                done,
                jobs,
                ..
            } => {
                assert_eq!(*seq, 42);
                assert_eq!(*chunk_index, idx);
                assert_eq!(*chunk_count, chunks.len());
                assert_eq!(*done, idx + 1 == chunks.len());
                total_seen += jobs.len();
            }
            other => panic!("expected Snapshot event, got {other:?}"),
        }
    }
    assert_eq!(total_seen, 100);

    // 3. Single-frame Snapshot RPC packs within limit and reports truncation explicitly.
    let bounded_resp = DaemonResponse::ok_snapshot_bounded(42, &jobs, 4096);
    let encoded_resp = serde_json::to_vec(&bounded_resp).unwrap();
    assert!(encoded_resp.len() < 4096);
    assert!(bounded_resp.truncated);
    assert_eq!(bounded_resp.total_jobs, Some(100));
    assert!(bounded_resp.jobs.as_ref().unwrap().len() < 100);

    // 4. Empty snapshot emits a single done=true chunk.
    let empty_chunks = chunk_snapshot_events(7, &[], MAX_IPC_LINE_BYTES);
    assert_eq!(empty_chunks.len(), 1);
    assert!(matches!(
        &empty_chunks[0],
        DaemonEvent::Snapshot {
            seq: 7,
            chunk_index: 0,
            chunk_count: 1,
            done: true,
            jobs,
            ..
        } if jobs.is_empty()
    ));
}

#[test]
fn local_ipc_listener_and_client_roundtrip_and_timeout() {
    let unique_catalog = format!(
        "wingpv-ipc-test-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let endpoint = IpcEndpoint::for_catalog_path(&unique_catalog);
    let listener = IpcListener::bind(&endpoint).expect("bind local IPC endpoint");
    let expected_endpoint = endpoint.display().to_string();

    let server = thread::spawn(move || {
        // First connection: normal Status request.
        let mut stream = listener.accept().expect("accept client");
        let line = read_bounded_line_with_timeout(
            &mut stream,
            MAX_IPC_LINE_BYTES,
            Duration::from_secs(2),
        )
        .expect("read request")
        .expect("non-eof");
        let req: DaemonRequest = serde_json::from_str(&line).expect("parse request");
        assert_eq!(req, DaemonRequest::Status);

        let resp = DaemonResponse::ok_status(DaemonStatus {
            protocol_version: IPC_PROTOCOL_VERSION,
            pid: std::process::id(),
            catalog_path: "cat.db".to_string(),
            host_id: "host-1".to_string(),
            endpoint: expected_endpoint,
            uptime_ms: 42,
            ticks: 3,
            in_flight_workers: 0,
            active_jobs: 0,
            queued_jobs: 0,
            preempted_jobs: 0,
            subscribers: 0,
            idle: true,
        });
        write_json_line_with_timeout(&mut stream, &resp, Duration::from_secs(2))
            .expect("write response");

        // Second connection: silent client must time out cleanly.
        let mut stalled = listener.accept().expect("accept stalled client");
        let err = read_bounded_line_with_timeout(
            &mut stalled,
            MAX_IPC_LINE_BYTES,
            Duration::from_millis(120),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    });

    let mut client = IpcStream::connect(&endpoint).expect("connect to local IPC endpoint");
    write_json_line(&mut client, &DaemonRequest::Status).expect("send request");
    let mut reader = BufReader::new(client);
    let line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
        .expect("read response")
        .expect("non-eof");
    let resp: DaemonResponse = serde_json::from_str(&line).expect("parse response");
    assert!(resp.ok);
    assert_eq!(resp.protocol_version, IPC_PROTOCOL_VERSION);
    let st = resp.status.expect("status payload");
    assert_eq!(st.pid, std::process::id());
    assert!(st.idle);

    let _silent_client = IpcStream::connect(&endpoint).expect("connect silent client");
    server.join().expect("server thread panicked");
}

#[cfg(unix)]
#[test]
fn unix_bind_refuses_and_preserves_existing_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("wingpv-ipc-test");
    std::fs::create_dir(&app_dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&app_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = app_dir.join("wingpv-daemon-regular.sock");
    std::fs::write(&sock_path, b"do-not-delete").unwrap();

    let ep = IpcEndpoint {
        tag: "regular".to_string(),
        socket_path: sock_path.clone(),
        display: sock_path.to_string_lossy().into_owned(),
    };
    let err = IpcListener::bind(&ep)
        .err()
        .expect("bind should refuse regular file");
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&sock_path).unwrap(), b"do-not-delete");
}

#[test]
fn write_json_line_with_timeout_does_not_block_for_unread_peer_and_times_out_when_buffer_full() {
    let unique_catalog = format!(
        "wingpv-ipc-nonblock-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let endpoint = IpcEndpoint::for_catalog_path(&unique_catalog);
    let listener = IpcListener::bind(&endpoint).expect("bind local IPC endpoint");

    // Part A: unread peer sleeps 700ms before reading; server write(100ms) + drop must return promptly.
    let ep_a = endpoint.clone();
    let client_a = thread::spawn(move || {
        let stream = IpcStream::connect(&ep_a).expect("connect client A");
        thread::sleep(Duration::from_millis(700));
        let mut reader = BufReader::new(stream);
        let line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
            .expect("client A read")
            .expect("client A non-eof");
        let resp: DaemonResponse = serde_json::from_str(&line).expect("parse client A response");
        assert!(resp.ok);
    });

    let mut server_a = listener.accept().expect("accept client A");
    let start_a = Instant::now();
    write_json_line_with_timeout(
        &mut server_a,
        &DaemonResponse::ok_empty(),
        Duration::from_millis(100),
    )
    .expect("small write fits in kernel buffer without waiting for peer");
    drop(server_a);
    let elapsed_a = start_a.elapsed();
    assert!(
        elapsed_a < Duration::from_millis(400),
        "write + drop blocked for unread peer: {elapsed_a:?}"
    );
    client_a.join().expect("client A panicked");

    // Part B: keep writing ~32 KiB payloads to an unread peer until the kernel buffer fills
    // and verify TimedOut is returned within a bounded duration and closes promptly on drop.
    let mut client_b = IpcStream::connect(&endpoint).expect("connect client B");
    let mut server_b = listener.accept().expect("accept client B");
    let payload = DaemonResponse::err("z".repeat(32_000));
    let mut timed_out = false;
    for _ in 0..256 {
        let iter_start = Instant::now();
        match write_json_line_with_timeout(&mut server_b, &payload, Duration::from_millis(100)) {
            Ok(()) => {
                assert!(
                    iter_start.elapsed() < Duration::from_millis(500),
                    "single write exceeded bound"
                );
            }
            Err(err) => {
                assert_eq!(err.kind(), io::ErrorKind::TimedOut, "unexpected err: {err}");
                assert!(
                    iter_start.elapsed() < Duration::from_millis(500),
                    "timed out write exceeded bound: {:?}",
                    iter_start.elapsed()
                );
                timed_out = true;
                break;
            }
        }
    }
    assert!(
        timed_out,
        "expected write_json_line_with_timeout to return TimedOut once buffer filled"
    );
    drop(server_b);
    thread::sleep(Duration::from_millis(50));
    assert!(
        client_b.write_all(b"probe\n").is_err(),
        "timed-out server stream must close promptly instead of lingering"
    );
}

#[test]
fn wait_for_peer_close_disconnects_unread_peer_within_deadline_and_returns_fast_on_close() {
    let unique_catalog = format!(
        "wingpv-ipc-close-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let endpoint = IpcEndpoint::for_catalog_path(&unique_catalog);
    let listener = IpcListener::bind(&endpoint).expect("bind local IPC endpoint");

    // 1. Unread peer: wait_for_peer_close must time out cleanly and dropping server must
    // close the OS handle immediately (never lingering in background flush pool).
    let mut unread_client = IpcStream::connect(&endpoint).expect("connect unread client");
    let mut server_unread = listener.accept().expect("accept unread client");
    write_json_line_with_timeout(
        &mut server_unread,
        &DaemonResponse::ok_empty(),
        Duration::from_millis(100),
    )
    .expect("write response to unread client");

    let start_unread = Instant::now();
    wait_for_peer_close(&mut server_unread, Duration::from_millis(250));
    drop(server_unread);
    let elapsed_unread = start_unread.elapsed();
    assert!(
        elapsed_unread < Duration::from_millis(600),
        "wait_for_peer_close + drop exceeded deadline: {elapsed_unread:?}"
    );

    thread::sleep(Duration::from_millis(50));
    assert!(
        unread_client.write_all(b"probe\n").is_err(),
        "unread peer must observe disconnect promptly after wait_for_peer_close + drop"
    );

    // 2. Normal peer: reads response and closes immediately; server must return quickly
    // without waiting for the full timeout while delivering the complete response.
    let ep_ok = endpoint.clone();
    let ok_client = thread::spawn(move || {
        let stream = IpcStream::connect(&ep_ok).expect("connect normal client");
        let mut reader = BufReader::new(stream);
        let line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
            .expect("read normal response")
            .expect("normal response non-eof");
        let resp: DaemonResponse = serde_json::from_str(&line).expect("parse normal response");
        assert!(resp.ok);
    });

    let mut server_ok = listener.accept().expect("accept normal client");
    write_json_line_with_timeout(
        &mut server_ok,
        &DaemonResponse::ok_empty(),
        Duration::from_millis(100),
    )
    .expect("write response to normal client");
    let start_ok = Instant::now();
    wait_for_peer_close(&mut server_ok, Duration::from_millis(500));
    let elapsed_ok = start_ok.elapsed();
    drop(server_ok);
    ok_client.join().expect("normal client panicked");
    assert!(
        elapsed_ok < Duration::from_millis(250),
        "wait_for_peer_close waited too long after normal peer close: {elapsed_ok:?}"
    );
}

#[cfg(unix)]
#[test]
fn unix_connect_with_timeout_bounds_full_backlog_connect() {
    use rustix::net::{
        bind, listen, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
    };

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("backlog.sock");
    let server_fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .expect("create unix server socket");
    let addr = SocketAddrUnix::new(&sock_path).expect("unix addr");
    bind(&server_fd, &addr).expect("bind unix socket");
    listen(&server_fd, 1).expect("listen with backlog=1");

    let ep = IpcEndpoint {
        tag: "backlog".to_string(),
        socket_path: sock_path,
        display: "backlog".to_string(),
    };

    // Saturate the backlog=1 queue using non-blocking connect_with_timeout.
    let mut held = Vec::new();
    let mut hit_err = None;
    for _ in 0..32 {
        match IpcStream::connect_with_timeout(&ep, Duration::from_millis(80)) {
            Ok(stream) => held.push(stream),
            Err(err) => {
                hit_err = Some(err);
                break;
            }
        }
    }
    let first_err = hit_err.expect("expected backlog saturation error within 32 connections");
    assert!(
        matches!(
            first_err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused | io::ErrorKind::WouldBlock
        ),
        "unexpected backlog saturation error: {first_err}"
    );

    // An additional connect against the full backlog must return within the timeout bound.
    let start = Instant::now();
    let err = IpcStream::connect_with_timeout(&ep, Duration::from_millis(120))
        .err()
        .expect("connect against full backlog must fail");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "connect_with_timeout blocked on full backlog: {elapsed:?}"
    );
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused | io::ErrorKind::WouldBlock
        ),
        "unexpected full-backlog error: {err}"
    );
    drop(held);
}
