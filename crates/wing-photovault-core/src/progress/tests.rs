use super::*;

#[test]
fn job_event_roundtrip_and_schema_validation() {
    let mut ev = JobEvent::new(JobEventType::Progress, 1, "job-001", "verify");
    ev.attempt_id = Some("att-001".into());
    ev.state = Some("running".into());
    ev.phase = Some("hashing".into());
    ev.storage_id = Some("hdd_archive".into());
    ev.done = 25;
    ev.total = Some(100);
    ev.unit = Some("files".into());
    ev.bytes_done = 1024 * 1024;
    ev.bytes_total = Some(4 * 1024 * 1024);
    ev.rate_bps = Some(512 * 1024);
    ev.eta_secs = Some(6);

    let line = ev.to_json_line().unwrap();
    assert!(!line.contains('\n'));
    let parsed = JobEvent::from_json_line(&line).unwrap();
    assert_eq!(parsed, ev);

    // Unsupported schema_version is rejected.
    let bad = line.replace(r#""schema_version":1"#, r#""schema_version":99"#);
    assert!(JobEvent::from_json_line(&bad).is_err());

    // Empty job_id is rejected.
    let empty_id = line.replace(r#""job_id":"job-001""#, r#""job_id":""#);
    assert!(JobEvent::from_json_line(&empty_id).is_err());
}

#[test]
fn emitter_assigns_monotonic_event_seq() {
    let mut emitter = JobEventEmitter::new(Vec::<u8>::new());
    let s1 = emitter
        .emit(JobEvent::new(JobEventType::StateChanged, 0, "job-1", "scan"))
        .unwrap();
    let s2 = emitter
        .emit(JobEvent::new(JobEventType::Progress, 0, "job-1", "scan"))
        .unwrap();
    assert_eq!(s1, 1);
    assert_eq!(s2, 2);

    let raw = String::from_utf8(emitter.into_inner()).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(JobEvent::from_json_line(lines[0]).unwrap().event_seq, 1);
    assert_eq!(JobEvent::from_json_line(lines[1]).unwrap().event_seq, 2);
}
