use std::collections::HashMap;
use std::path::Path;

use wing_photovault_core::ipc::{DaemonEvent, DaemonJobSummary};

use super::*;

fn sample_job(id: &str, state: &str) -> DaemonJobSummary {
    DaemonJobSummary {
        job_id: id.to_string(),
        op_type: "backup".to_string(),
        state: state.to_string(),
        pause_reason: None,
        priority: "high".to_string(),
        phase: Some("copy".to_string()),
        progress_done: 5,
        progress_total: Some(10),
        progress_unit: Some("files".to_string()),
        bytes_done: 500,
        bytes_total: Some(1000),
        rate_bps: Some(1024 * 1024),
        eta_secs: Some(65),
        message: None,
        error_code: None,
        created_at: 100,
        updated_at: 200,
        started_at: Some(110),
        finished_at: None,
    }
}

#[test]
fn apply_daemon_event_handles_chunked_snapshot_upsert_remove_and_shutdown() {
    let mut map = HashMap::new();
    let mut pending = Vec::new();

    // Chunk 0 of 2 must not clear previous entries until done.
    map.insert("old".into(), sample_job("old", "completed"));
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Snapshot {
            protocol_version: 1,
            seq: 1,
            chunk_index: 0,
            chunk_count: 2,
            done: false,
            jobs: vec![sample_job("j1", "running")],
        }
    ));
    assert!(map.contains_key("old"));

    // Final chunk replaces map atomically with assembled snapshot.
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Snapshot {
            protocol_version: 1,
            seq: 1,
            chunk_index: 1,
            chunk_count: 2,
            done: true,
            jobs: vec![sample_job("j2", "queued")],
        }
    ));
    assert!(!map.contains_key("old"));
    assert_eq!(map.len(), 2);

    // Upsert updates existing job.
    let mut j1_done = sample_job("j1", "completed");
    j1_done.progress_done = 10;
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Upsert {
            seq: 2,
            job: Box::new(j1_done),
        }
    ));
    assert_eq!(map["j1"].state, "completed");

    // Remove deletes job.
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Remove {
            seq: 3,
            job_id: "j2".into(),
        }
    ));
    assert!(!map.contains_key("j2"));

    // Heartbeat keeps stream alive; Shutdown ends it.
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Heartbeat { seq: 4 }
    ));
    assert!(!apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Shutdown { seq: 5 }
    ));
}

#[test]
fn detect_job_transitions_skips_initial_and_emits_terminal_transitions() {
    let prev = HashMap::from([
        ("j1".to_string(), "running".to_string()),
        ("j2".to_string(), "completed".to_string()),
    ]);
    let mut j1 = sample_job("j1", "failed");
    j1.error_code = Some("OFFLINE".into());
    let j2 = sample_job("j2", "completed");
    let j3 = sample_job("j3", "completed"); // newly observed terminal job -> no false positive

    let transitions = detect_job_transitions(&prev, &[j1, j2, j3]);
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0].job_id, "j1");
    assert_eq!(transitions[0].from_state, "running");
    assert_eq!(transitions[0].to_state, "failed");
    assert_eq!(transitions[0].error_code.as_deref(), Some("OFFLINE"));
}

#[test]
fn progress_formatting_and_bucket_counts() {
    let mut job = sample_job("j1", "running");
    assert_eq!(compute_progress_fraction(&job), Some(0.5));

    // Falls back to item count when bytes_total is missing or zero.
    job.bytes_total = None;
    job.progress_done = 3;
    job.progress_total = Some(12);
    assert_eq!(compute_progress_fraction(&job), Some(0.25));

    // Clamps over-100% values.
    job.progress_done = 20;
    assert_eq!(compute_progress_fraction(&job), Some(1.0));

    assert_eq!(format_rate_bps(None), "-");
    assert_eq!(format_rate_bps(Some(0)), "-");
    assert!(format_rate_bps(Some(1024 * 1024)).ends_with("/s"));
    assert_eq!(format_eta_secs(None), "-");
    assert_eq!(format_eta_secs(Some(45)), "45秒");
    assert_eq!(format_eta_secs(Some(65)), "1分05秒");
    assert_eq!(format_eta_secs(Some(3660)), "1時間01分");

    let jobs = vec![
        sample_job("a", "running"),
        sample_job("b", "pausing"),
        sample_job("c", "queued"),
        sample_job("d", "blocked"),
        sample_job("e", "completed"),
    ];
    assert_eq!(count_job_buckets(&jobs), (2, 1, 1));

    let (lbl, _) = job_state_label_and_color("paused", Some("preempted"));
    assert!(lbl.contains("自動再開待ち"));
    assert!(canonical_catalog_path_for_ipc(Path::new("wing-photovault.toml"), "").is_none());
    assert!(
        canonical_catalog_path_for_ipc(Path::new("wing-photovault.toml"), "vault.db").is_some()
    );
}
