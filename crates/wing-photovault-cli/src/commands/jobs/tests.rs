use super::*;
use tempfile::tempdir;
use wing_photovault_core::safety_lock::{LockMode, SafetyLockDir};
use wing_photovault_db::{
    JobPriority, JobResourceSpec, NewJobInput, ResourceKind, ResumePolicy,
};

fn write_test_config(dir: &Path) -> (PathBuf, PathBuf) {
    let db_path = dir.join("catalog.db");
    let cfg_path = dir.join("wing-photovault.toml");
    let toml_body = format!(
        "[host]\nid = \"host-test\"\nname = \"Test Host\"\n\n[general]\ndb_path = \"{}\"\n",
        db_path.to_string_lossy().replace('\\', "/")
    );
    std::fs::write(&cfg_path, toml_body).unwrap();
    (cfg_path, db_path)
}

#[test]
fn jobs_list_and_purge_dry_run_do_not_create_missing_jobs_db() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path) = write_test_config(dir.path());
    let expected_jobs_db = JobsDatabase::default_path_for_catalog(&db_path);
    assert!(!expected_jobs_db.exists());

    let list_args = JobsArgs {
        subcommand: None,
        all: false,
        all_catalogs: false,
        state: vec![],
        limit: 50,
        detect_interrupted: false,
    };
    cmd_jobs(&cfg_path, &list_args, OutputFormat::Json).unwrap();
    assert!(!expected_jobs_db.exists());

    let purge_args = JobsArgs {
        subcommand: Some(JobsSubcommand::Purge {
            older_than_days: Some(0),
            keep: Some(0),
            dry_run: true,
        }),
        all: false,
        all_catalogs: false,
        state: vec![],
        limit: 50,
        detect_interrupted: false,
    };
    cmd_jobs(&cfg_path, &purge_args, OutputFormat::Json).unwrap();
    assert!(!expected_jobs_db.exists());
}

#[test]
fn jobs_control_resume_detect_interrupted_and_follow_work_end_to_end() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path) = write_test_config(dir.path());
    std::fs::write(&db_path, b"").unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let jobs_db_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    let job = jdb
        .create_job(&NewJobInput {
            catalog_path: canonical_catalog_path_string(&db_path),
            catalog_id: None,
            host_id: "host-test".into(),
            op_type: "verify".into(),
            op_group_id: Some("verify-1".into()),
            args_json: r#"["verify"]"#.into(),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![JobResourceSpec {
                kind: ResourceKind::Catalog,
                id: "catalog".into(),
                mode: LockMode::Shared,
            }],
        })
        .unwrap();

    let (att, guard) = jdb.start_attempt(&job.job_id, 1234, &lock_dir).unwrap();

    // Pause via CLI command -> transitions Running -> Pausing.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Pause {
                job_id: job.job_id.clone(),
            }),
            all: false,
            all_catalogs: false,
            state: vec![],
            limit: 50,
            detect_interrupted: false,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Pausing
    );

    // Worker honors pause and finishes attempt atomically, then releases lock.
    jdb.finish_attempt_and_transition(
        &job.job_id,
        &att.attempt_id,
        JobState::Paused,
        Some(PauseReason::User),
        Some(0),
        Some("paused at batch boundary"),
        None,
    )
    .unwrap();
    drop(guard);

    // Follow returns immediately for Paused state without hanging.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Follow {
                job_id: job.job_id.clone(),
                interval_ms: 50,
            }),
            all: false,
            all_catalogs: false,
            state: vec![],
            limit: 50,
            detect_interrupted: false,
        },
        OutputFormat::Jsonl,
    )
    .unwrap();

    // Resume via CLI -> Paused -> Queued.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job.job_id.clone(),
            }),
            all: false,
            all_catalogs: false,
            state: vec![],
            limit: 50,
            detect_interrupted: false,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Queued
    );

    // Cancel via CLI -> Queued -> Cancelled directly.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Cancel {
                job_id: job.job_id.clone(),
            }),
            all: false,
            all_catalogs: false,
            state: vec![],
            limit: 50,
            detect_interrupted: false,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Cancelled
    );

    // Show works on finished job.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Show {
                job_id: job.job_id.clone(),
            }),
            all: false,
            all_catalogs: false,
            state: vec![],
            limit: 50,
            detect_interrupted: false,
        },
        OutputFormat::Text,
    )
    .unwrap();
}
