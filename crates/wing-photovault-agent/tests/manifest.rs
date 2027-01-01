use std::{fs, process::Command};
#[test]
fn jsonl_progress_and_retry_preserve_output() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source");
    fs::create_dir(&src).unwrap();
    let path = dir.path().join("result.jsonl");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wingpv-agent"));
    cmd.arg(&src)
        .args(["--storage", "nas", "--progress-every", "1"]);
    let empty = cmd.output().unwrap();
    assert!(empty.status.success() && empty.stdout.is_empty());
    fs::write(src.join("test.jpg"), b"fixture").unwrap();
    let emitted = cmd.output().unwrap();
    assert!(emitted.status.success());
    let json: serde_json::Value = serde_json::from_slice(&emitted.stdout).unwrap();
    assert_eq!(json["storage_id"], "nas");
    assert!(String::from_utf8_lossy(&emitted.stderr).contains("emitted=1"));
    cmd.arg("--output").arg(&path);
    assert!(cmd.output().unwrap().status.success());
    let before = fs::read(&path).unwrap();
    assert!(!cmd.output().unwrap().status.success());
    assert_eq!(before, fs::read(path).unwrap());
}

#[test]
fn structured_jsonl_progress_emits_job_events_on_stderr_and_keeps_stdout_pure() {
    use wing_photovault_core::progress::{JobEvent, JobEventType};

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.jpg"), b"photo-a").unwrap();
    fs::write(src.join("b.jpg"), b"photo-b").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_wingpv-agent"))
        .arg(&src)
        .args([
            "--storage",
            "nas_saturn",
            "--progress-format",
            "jsonl",
            "--job-id",
            "agent-job-1",
            "--progress-every",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8(out.stdout).unwrap();
    let stdout_lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(stdout_lines.len(), 2, "stdout={stdout}");
    for line in stdout_lines {
        let rec: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(rec["storage_id"], "nas_saturn");
    }

    let stderr = String::from_utf8(out.stderr).unwrap();
    let events: Vec<JobEvent> = stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| JobEvent::from_json_line(l).expect("valid JobEvent JSONL"))
        .collect();
    assert!(events.len() >= 3, "expected start + progress + completed: {events:?}");
    for (idx, ev) in events.iter().enumerate() {
        assert_eq!(ev.event_seq, (idx as u64) + 1);
        assert_eq!(ev.job_id, "agent-job-1");
        assert_eq!(ev.storage_id.as_deref(), Some("nas_saturn"));
    }
    assert_eq!(events.first().unwrap().event_type, JobEventType::StateChanged);
    assert_eq!(events.first().unwrap().state.as_deref(), Some("running"));
    assert!(events.iter().any(|e| e.event_type == JobEventType::Progress));
    assert_eq!(events.last().unwrap().event_type, JobEventType::StateChanged);
    assert_eq!(events.last().unwrap().state.as_deref(), Some("completed"));
    assert_eq!(events.last().unwrap().done, 2);
}
