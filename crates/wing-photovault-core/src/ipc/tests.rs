use super::*;
use std::io::Cursor;
use std::thread;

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
fn local_ipc_listener_and_client_roundtrip_status_request() {
    let unique_catalog = format!(
        "wingpv-ipc-test-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let endpoint = IpcEndpoint::for_catalog_path(&unique_catalog);
    let listener = IpcListener::bind(&endpoint).expect("bind local IPC endpoint");
    let expected_endpoint = endpoint.display().to_string();

    let server = thread::spawn(move || {
        let mut stream = listener.accept().expect("accept client");
        let mut reader = BufReader::new(&mut stream);
        let line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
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
        write_json_line(reader.get_mut(), &resp).expect("write response");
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

    server.join().expect("server thread panicked");
}
