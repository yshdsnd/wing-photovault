use super::*;

#[test]
fn queued_job_args_accepts_allowlisted_worker_commands() {
    for (op, argv) in [
        ("scan", vec!["scan", "ssd_hot", "--max-duration=30m", "--ac-power-only"]),
        ("verify", vec!["verify", "hdd_archive", "--cooldown-every", "1", "--max-duration=15m", "--ac-power-only"]),
        ("backup", vec!["backup", "--to", "nas_backup", "--ac-power-only"]),
        ("move", vec!["move", "ssd_hot:2026", "--to", "ssd_warm", "--yes"]),
        ("import", vec!["import", "/card", "--to", "ssd_hot"]),
    ] {
        let json = serde_json::to_string(&QueuedJobArgs {
            schema_version: QUEUED_JOB_ARGS_SCHEMA_VERSION,
            argv: argv.iter().map(|s| s.to_string()).collect(),
        })
        .unwrap();
        let parsed = QueuedJobArgs::parse_and_validate(&json, op).expect("valid args");
        assert_eq!(parsed.argv[0], op);
    }
}

#[test]
fn queued_job_args_rejects_invalid_schema_subcommands_and_forbidden_flags() {
    // Wrong schema_version
    let bad_ver = r#"{"schema_version":2,"argv":["scan","ssd_hot"]}"#;
    assert!(QueuedJobArgs::parse_and_validate(bad_ver, "scan").is_err());

    // Disallowed subcommand
    let bad_sub = r#"{"schema_version":1,"argv":["db","restore","snap.db"]}"#;
    assert!(QueuedJobArgs::parse_and_validate(bad_sub, "db").is_err());

    // op_type mismatch
    let mismatch = r#"{"schema_version":1,"argv":["verify","hdd"]}"#;
    assert!(QueuedJobArgs::parse_and_validate(mismatch, "scan").is_err());

    // Empty argv
    let empty = r#"{"schema_version":1,"argv":[]}"#;
    assert!(QueuedJobArgs::parse_and_validate(empty, "scan").is_err());

    // Forbidden flags (exact and --flag=value forms)
    for tok in [
        "--job-id",
        "--job-id=abc",
        "--config",
        "--config=other.toml",
        "-c",
        "-c=other.toml",
        "--dry-run",
        "-n",
        "--background",
        "--background=true",
        "-b",
        "--foreground",
        "--foreground=true",
        "-f",
        "--help",
        "-h",
        "--help-expert",
    ] {
        let raw = serde_json::to_string(&QueuedJobArgs {
            schema_version: 1,
            argv: vec!["scan".into(), tok.into()],
        })
        .unwrap();
        assert!(
            QueuedJobArgs::parse_and_validate(&raw, "scan").is_err(),
            "expected forbidden token '{tok}' to be rejected"
        );
    }

    // Empty / NUL tokens
    let nul = r#"{"schema_version":1,"argv":["scan","a\u0000b"]}"#;
    assert!(QueuedJobArgs::parse_and_validate(nul, "scan").is_err());
    let blank = r#"{"schema_version":1,"argv":["scan",""]}"#;
    assert!(QueuedJobArgs::parse_and_validate(blank, "scan").is_err());
}

#[test]
fn handle_finished_child_blocks_exit_zero_unadopted_queued_job() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_db = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();
    let queued = jobs_db
        .create_job(&wing_photovault_db::NewJobInput {
            catalog_path: dir.path().join("catalog.db").to_string_lossy().into_owned(),
            catalog_id: Some("cat-1".to_string()),
            host_id: "host-1".to_string(),
            op_type: "move".to_string(),
            op_group_id: None,
            args_json: r#"{"schema_version":1,"argv":["move","ssd_hot:/empty","--to","ssd_warm","--yes"]}"#
                .to_string(),
            priority: JobPriority::Normal,
            resume_policy: wing_photovault_db::ResumePolicy::Manual,
            resources: vec![
                JobResourceSpec {
                    kind: ResourceKind::Catalog,
                    id: "catalog".to_string(),
                    mode: wing_photovault_core::safety_lock::LockMode::Shared,
                },
                JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: "ssd_hot".to_string(),
                    mode: wing_photovault_core::safety_lock::LockMode::Exclusive,
                },
            ],
        })
        .unwrap();

    let mut report = JobRunReport::default();
    let mut backoff = HashMap::new();
    handle_finished_child(&queued.job_id, 0, Some(0), &jobs_db, &mut report, &mut backoff);

    assert_eq!(report.blocked, 1);
    assert_eq!(report.blocked_job_ids, vec![queued.job_id.clone()]);
    assert!(backoff.is_empty());
    let after = jobs_db.get_job(&queued.job_id).unwrap().unwrap();
    assert_eq!(after.state, JobState::Blocked);
    assert_eq!(after.error_code.as_deref(), Some("WORKER_DID_NOT_ADOPT"));
}
