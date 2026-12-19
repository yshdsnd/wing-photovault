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
