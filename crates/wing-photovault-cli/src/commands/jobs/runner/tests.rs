use super::*;

#[test]
fn queued_job_args_accepts_allowlisted_worker_commands() {
    for (op, argv) in [
        ("scan", vec!["scan", "ssd_hot"]),
        ("verify", vec!["verify", "hdd_archive", "--cooldown-every", "1"]),
        ("backup", vec!["backup", "--to", "nas_backup"]),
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
