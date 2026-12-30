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
fn build_canonical_worker_argv_strips_bundled_short_flags_and_preserves_flags() {
    // Bundled short flags (-bq) and abbreviated subcommand (sc -> scan) are canonicalized away.
    let cli = Cli::try_parse_from([
        "wingpv",
        "--config",
        "vault.toml",
        "--format",
        "json",
        "scan",
        "ssd_hot",
        "-bq",
        "--full",
        "--max-files",
        "10",
    ])
    .expect("parse bundled flags");
    assert!(cli.background);
    let argv = build_canonical_worker_argv(&cli.command, None).expect("canonical argv");
    assert_eq!(argv, vec!["scan", "ssd_hot", "--full", "--max-files=10"]);

    // Import uses the resolved absolute source path and never injects --yes.
    let cli_imp = Cli::try_parse_from([
        "wingpv",
        "import",
        "card",
        "--to",
        "ssd_hot",
        "--event",
        "trip",
        "-b",
        "--no-sidecars",
    ])
    .expect("parse import");
    let abs_src = if cfg!(windows) {
        r"C:\tmp\dir_a\card"
    } else {
        "/tmp/dir_a/card"
    };
    let argv_imp =
        build_canonical_worker_argv(&cli_imp.command, Some(abs_src)).expect("canonical import");
    assert_eq!(
        argv_imp,
        vec![
            "import",
            abs_src,
            "--to=ssd_hot",
            "--event=trip",
            "--layout=YYYY/YYYY_MM_DD",
            "--no-sidecars",
        ]
    );
    assert!(!argv_imp.iter().any(|t| t == "--yes"));

    // Move preserves explicit --yes ONLY when provided by caller.
    let cli_mv_no_yes =
        Cli::try_parse_from(["wingpv", "move", "ssd_hot", "ssd_warm", "-b"]).expect("parse move");
    let argv_mv_no_yes =
        build_canonical_worker_argv(&cli_mv_no_yes.command, None).expect("canonical move");
    assert!(!argv_mv_no_yes.iter().any(|t| t == "--yes"));

    let cli_mv_yes = Cli::try_parse_from(["wingpv", "move", "ssd_hot", "ssd_warm", "-b", "--yes"])
        .expect("parse move --yes");
    let argv_mv_yes =
        build_canonical_worker_argv(&cli_mv_yes.command, None).expect("canonical move --yes");
    assert!(argv_mv_yes.iter().any(|t| t == "--yes"));
}
