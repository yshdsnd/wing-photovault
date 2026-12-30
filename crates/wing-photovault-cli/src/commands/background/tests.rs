use super::*;

fn base_inputs() -> ModeInputs {
    ModeInputs {
        explicit_bg: false,
        explicit_fg: false,
        has_adopt_job_id: false,
        default_background: false,
        is_tty: true,
        format: OutputFormat::Text,
        subcommand_eligible: true,
        has_dry_run: false,
        has_export_jsonl: false,
    }
}

#[test]
fn execution_mode_matrix_enforces_explicit_default_tty_json_and_dry_run_rules() {
    // Default is always Foreground.
    assert_eq!(
        resolve_execution_mode(base_inputs()).unwrap(),
        ExecutionMode::Foreground
    );

    // Explicit -b works in non-TTY and JSON/JSONL.
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            explicit_bg: true,
            is_tty: false,
            format: OutputFormat::Json,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Background
    );
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            explicit_bg: true,
            is_tty: false,
            format: OutputFormat::Jsonl,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Background
    );

    // Explicit -b rejections (Fail Closed).
    assert!(resolve_execution_mode(ModeInputs {
        explicit_bg: true,
        explicit_fg: true,
        ..base_inputs()
    })
    .is_err());
    assert!(resolve_execution_mode(ModeInputs {
        explicit_bg: true,
        has_adopt_job_id: true,
        ..base_inputs()
    })
    .is_err());
    assert!(resolve_execution_mode(ModeInputs {
        explicit_bg: true,
        has_dry_run: true,
        ..base_inputs()
    })
    .is_err());
    assert!(resolve_execution_mode(ModeInputs {
        explicit_bg: true,
        has_export_jsonl: true,
        ..base_inputs()
    })
    .is_err());
    assert!(resolve_execution_mode(ModeInputs {
        explicit_bg: true,
        subcommand_eligible: false,
        ..base_inputs()
    })
    .is_err());

    // Adopted worker always runs in Foreground.
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            has_adopt_job_id: true,
            default_background: true,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Foreground
    );

    // Implicit default_background applies ONLY for TTY + Text + eligible + non-dry-run.
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            default_background: true,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Background
    );
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            default_background: true,
            is_tty: false,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Foreground
    );
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            default_background: true,
            format: OutputFormat::Json,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Foreground
    );
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            default_background: true,
            explicit_fg: true,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Foreground
    );
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            default_background: true,
            has_dry_run: true,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Foreground
    );
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            default_background: true,
            has_export_jsonl: true,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Foreground
    );
    assert_eq!(
        resolve_execution_mode(ModeInputs {
            default_background: true,
            subcommand_eligible: false,
            ..base_inputs()
        })
        .unwrap(),
        ExecutionMode::Foreground
    );
}

#[test]
fn build_worker_argv_strips_global_and_bg_flags_and_preserves_positional_args() {
    let raw: Vec<String> = [
        "--config",
        "vault.toml",
        "-b",
        "scan",
        "ssd_hot",
        "--format",
        "json",
        "--full",
        "--no-color",
        "--background",
        "--quiet",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(build_worker_argv(&raw), vec!["scan", "ssd_hot", "--full"]);

    let raw_eq: Vec<String> = [
        "-cC:\\vault.toml",
        "--lang=ja",
        "import",
        "L:\\DCIM",
        "--to",
        "ssd_hot",
        "--foreground",
        "--",
        "-b",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let argv = build_worker_argv(&raw_eq);
    assert_eq!(argv, vec!["import", "L:\\DCIM", "--to", "ssd_hot", "--", "-b"]);
    assert!(!argv.iter().any(|t| t == "--yes"));
}
