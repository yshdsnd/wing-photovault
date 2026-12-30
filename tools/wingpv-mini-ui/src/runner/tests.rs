use super::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use eframe::egui;

#[test]
fn builds_safe_cli_args_with_option_injection_guard() {
    let cfg = Path::new(r"C:\test\wing-photovault.toml");
    let import_args = build_import_manifest_args(cfg, Path::new("-tricky.jsonl"), "nas_1");
    assert_eq!(
        import_args,
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "manifest",
            "import",
            "--storage",
            "nas_1",
            "--",
            "-tricky.jsonl",
        ]
    );

    let card = ImportParams {
        source_dir: r"L:\DCIM".into(),
        dst_storage_id: "ssd_hot_j".into(),
        subdir: "haneda".into(),
        advanced_mode: false,
        ..Default::default()
    };
    assert_eq!(
        build_import_args(cfg, &card, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "import",
            "--to",
            "ssd_hot_j",
            "--subdir",
            "haneda",
            "--dry-run",
            "--",
            r"L:\DCIM",
        ]
    );
    assert_eq!(
        build_import_args(cfg, &card, false),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "import",
            "--to",
            "ssd_hot_j",
            "--subdir",
            "haneda",
            "--yes",
            "--",
            r"L:\DCIM",
        ]
    );

    let backup = BackupParams {
        to_storage: "nas_eagle".into(),
        from_storage: "ssd_hot_j".into(),
        ..Default::default()
    };
    assert_eq!(
        build_backup_args(cfg, &backup, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "backup",
            "ssd_hot_j",
            "--to",
            "nas_eagle",
            "--dry-run",
        ]
    );
    assert_eq!(
        build_backup_args(cfg, &backup, false),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "backup",
            "ssd_hot_j",
            "--to",
            "nas_eagle",
            "--yes",
        ]
    );

    let prune = PruneMissingParams {
        storage: "nas_eagle".into(),
        path_contains: "._".into(),
        show: "25".into(),
    };
    assert_eq!(
        build_prune_missing_args(cfg, &prune, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "missing",
            "--prune",
            "nas_eagle",
            "--path",
            "._",
            "--limit",
            "25",
            "--dry-run",
        ]
    );
    // Empty storage MUST still preserve `--path` (never silently drop filter!)
    let prune_all_storages = PruneMissingParams {
        storage: String::new(),
        path_contains: "._".into(),
        show: "25".into(),
    };
    assert_eq!(
        build_prune_missing_args(cfg, &prune_all_storages, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "missing",
            "--prune",
            "--path",
            "._",
            "--limit",
            "25",
            "--dry-run",
        ]
    );

    let link = LinkDerivativesParams {
        storage: "ssd_hot_j".into(),
        path_contains: "Export".into(),
        raw_only: true,
        limit: "30".into(),
    };
    assert_eq!(
        build_link_derivatives_args(cfg, &link, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "derivatives",
            "--link",
            "ssd_hot_j",
            "--path",
            "Export",
            "--raw-only",
            "--limit",
            "30",
            "--dry-run",
        ]
    );
    let link_all_storages = LinkDerivativesParams {
        storage: String::new(),
        path_contains: "Export".into(),
        raw_only: false,
        limit: "30".into(),
    };
    assert_eq!(
        build_link_derivatives_args(cfg, &link_all_storages, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "derivatives",
            "--link",
            "--path",
            "Export",
            "--limit",
            "30",
            "--dry-run",
        ]
    );

    let quar = QuarantineParams {
        storage: "ssd_hot_j".into(),
        to_dir: String::new(),
        min_bytes: "1048576".into(),
        limit: "20".into(),
        restore_id: "42".into(),
        restore_all: false,
    };
    assert_eq!(
        build_quarantine_duplicates_args(cfg, &quar, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "duplicates",
            "--quarantine",
            "ssd_hot_j",
            "--min-bytes",
            "1048576",
            "--limit",
            "20",
            "--dry-run",
        ]
    );
    assert_eq!(
        build_restore_args(cfg, &quar, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "quarantine",
            "--restore",
            "42",
            "--dry-run",
        ]
    );

    let rec = RecoverParams {
        cleanup_tmp: true,
        storage: "ssd_hot_j".into(),
        min_age_mins: 45,
        limit: "10".into(),
    };
    assert_eq!(
        build_recover_args(cfg, &rec, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "journal",
            "--recover",
            "--cleanup-tmp",
            "ssd_hot_j",
            "--min-age-mins",
            "45",
            "--limit",
            "10",
            "--dry-run",
        ]
    );

    let st = StatsUiParams {
        category: StatsCategoryUi::Storage,
        percent: true,
        storage: StorageStatsUiParams {
            by_domain: true,
            by_format: true,
            coverage: true,
        },
        ..Default::default()
    };
    assert_eq!(
        build_stats_args(cfg, false, &st),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "stats",
            "--percent",
            "storage",
            "--by-domain",
            "--by-format",
            "--coverage",
        ]
    );
}

#[test]
fn stats_args_match_all_selectable_ui_states_and_prevent_cross_category_drops() {
    let cfg = Path::new(r"C:\test\wing-photovault.toml");

    for json in [false, true] {
        for percent in [false, true] {
            let mut prefix = vec![
                "--config".to_string(),
                r"C:\test\wing-photovault.toml".to_string(),
            ];
            if json {
                prefix.push("--format".to_string());
                prefix.push("json".to_string());
            }
            prefix.push("stats".to_string());
            if percent {
                prefix.push("--percent".to_string());
            }

            // Summary category: emits no subcommand and ignores inactive category options
            let summary = StatsUiParams {
                category: StatsCategoryUi::Summary,
                percent,
                storage: StorageStatsUiParams {
                    by_domain: true,
                    by_format: true,
                    coverage: true,
                },
                gear: GearStatsUiParams {
                    history: true,
                    cost: true,
                    split_extenders: true,
                },
                photos: PhotosStatsUiParams {
                    by_year: true,
                    focal: true,
                    focal_35mm: true,
                },
            };
            assert_eq!(build_stats_args(cfg, json, &summary), prefix);

            // Storage category: all 8 option combinations
            for mask in 0u8..8 {
                let by_domain = (mask & 1) != 0;
                let by_format = (mask & 2) != 0;
                let coverage = (mask & 4) != 0;
                let params = StatsUiParams {
                    category: StatsCategoryUi::Storage,
                    percent,
                    storage: StorageStatsUiParams {
                        by_domain,
                        by_format,
                        coverage,
                    },
                    // Regression: inactive photos/gear flags must never hijack Storage
                    gear: GearStatsUiParams {
                        history: true,
                        cost: true,
                        split_extenders: true,
                    },
                    photos: PhotosStatsUiParams {
                        by_year: true,
                        focal: true,
                        focal_35mm: true,
                    },
                };
                let mut expected = prefix.clone();
                expected.push("storage".to_string());
                if by_domain {
                    expected.push("--by-domain".to_string());
                }
                if by_format {
                    expected.push("--by-format".to_string());
                }
                if coverage {
                    expected.push("--coverage".to_string());
                }
                assert_eq!(build_stats_args(cfg, json, &params), expected);
            }

            // Gear category: all 8 option combinations
            for mask in 0u8..8 {
                let history = (mask & 1) != 0;
                let cost = (mask & 2) != 0;
                let split_extenders = (mask & 4) != 0;
                let params = StatsUiParams {
                    category: StatsCategoryUi::Gear,
                    percent,
                    // Regression: inactive storage/photos flags must never hijack Gear
                    storage: StorageStatsUiParams {
                        by_domain: true,
                        by_format: true,
                        coverage: true,
                    },
                    gear: GearStatsUiParams {
                        history,
                        cost,
                        split_extenders,
                    },
                    photos: PhotosStatsUiParams {
                        by_year: true,
                        focal: true,
                        focal_35mm: true,
                    },
                };
                let mut expected = prefix.clone();
                expected.push("gear".to_string());
                if history {
                    expected.push("--history".to_string());
                }
                if cost {
                    expected.push("--cost".to_string());
                }
                if split_extenders {
                    expected.push("--split-extenders".to_string());
                }
                assert_eq!(build_stats_args(cfg, json, &params), expected);
            }

            // Photos category: all 8 option combinations
            for mask in 0u8..8 {
                let by_year = (mask & 1) != 0;
                let focal = (mask & 2) != 0;
                let focal_35mm = (mask & 4) != 0;
                let params = StatsUiParams {
                    category: StatsCategoryUi::Photos,
                    percent,
                    // Regression: inactive storage/gear flags must never hijack Photos
                    storage: StorageStatsUiParams {
                        by_domain: true,
                        by_format: true,
                        coverage: true,
                    },
                    gear: GearStatsUiParams {
                        history: true,
                        cost: true,
                        split_extenders: true,
                    },
                    photos: PhotosStatsUiParams {
                        by_year,
                        focal,
                        focal_35mm,
                    },
                };
                let mut expected = prefix.clone();
                expected.push("photos".to_string());
                if by_year {
                    expected.push("--by-year".to_string());
                }
                if focal {
                    expected.push("--focal".to_string());
                }
                if focal_35mm {
                    expected.push("--35mm".to_string());
                }
                assert_eq!(build_stats_args(cfg, json, &params), expected);
            }
        }
    }
}

#[test]
fn stats_args_parse_and_execute_with_real_wingpv_cli() {
    let exe_name = if cfg!(windows) {
        "wingpv.exe"
    } else {
        "wingpv"
    };
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root");
    let wingpv = ["debug", "release"]
        .iter()
        .map(|p| repo_root.join("target").join(p).join(exe_name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| {
            panic!(
                "expected built `{exe_name}` in `{}`; run `cargo build -p wing-photovault-cli` first",
                repo_root.join("target").display()
            )
        });

    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp_dir = std::env::temp_dir().join(format!(
        "wingpv_mini_ui_stats_test_{}_{}",
        std::process::id(),
        uniq
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cfg_path = tmp_dir.join("wing-photovault.toml");
    let db_path = tmp_dir.join("photovault.db");
    let db_toml = db_path.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        &cfg_path,
        format!(
            "[host]\nid = \"mini-ui-test\"\nname = \"Mini UI Test\"\n\n[general]\ndb_path = \"{db_toml}\"\n"
        ),
    )
    .unwrap();

    let init_out = Command::new(&wingpv)
        .arg(crate::CLI_PROTOCOL_ARG)
        .args(["--config", &cfg_path.to_string_lossy(), "db", "init"])
        .output()
        .expect("spawn wingpv db init");
    assert!(
        init_out.status.success(),
        "wingpv db init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let cases = vec![
        StatsUiParams {
            category: StatsCategoryUi::Summary,
            percent: false,
            ..Default::default()
        },
        StatsUiParams {
            category: StatsCategoryUi::Summary,
            percent: true,
            ..Default::default()
        },
        StatsUiParams {
            category: StatsCategoryUi::Storage,
            percent: false,
            storage: StorageStatsUiParams::default(),
            ..Default::default()
        },
        StatsUiParams {
            category: StatsCategoryUi::Storage,
            percent: true,
            storage: StorageStatsUiParams {
                by_domain: true,
                by_format: true,
                coverage: true,
            },
            ..Default::default()
        },
        StatsUiParams {
            category: StatsCategoryUi::Gear,
            percent: false,
            gear: GearStatsUiParams::default(),
            ..Default::default()
        },
        StatsUiParams {
            category: StatsCategoryUi::Gear,
            percent: true,
            gear: GearStatsUiParams {
                history: true,
                cost: true,
                split_extenders: true,
            },
            ..Default::default()
        },
        StatsUiParams {
            category: StatsCategoryUi::Photos,
            percent: false,
            photos: PhotosStatsUiParams::default(),
            ..Default::default()
        },
        StatsUiParams {
            category: StatsCategoryUi::Photos,
            percent: true,
            photos: PhotosStatsUiParams {
                by_year: true,
                focal: true,
                focal_35mm: true,
            },
            ..Default::default()
        },
    ];

    for params in &cases {
        for json in [false, true] {
            let args = build_stats_args(&cfg_path, json, params);
            let out = Command::new(&wingpv)
                .arg(crate::CLI_PROTOCOL_ARG)
                .args(&args)
                .output()
                .expect("spawn wingpv stats");
            assert!(
                out.status.success(),
                "wingpv failed for args {:?}: status={:?}, stderr={}",
                args,
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            if json {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(
                    |e| panic!("invalid JSON for args {:?}: {e}\nstdout={stdout}", args),
                );
                assert!(parsed.is_object(), "expected JSON object for {:?}", args);
            }
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn import_and_backup_args_preserve_standard_and_advanced_mode_differences() {
    let cfg = Path::new(r"C:\test\wing-photovault.toml");

    // Import standard mode: empty optional fields + option-like source path guarded by `--`
    let std_empty = ImportParams {
        source_dir: "  --dry-run-card  ".into(),
        dst_storage_id: "   ".into(),
        subdir: "".into(),
        advanced_mode: false,
        date_layout: "YYYY-MM-DD".into(),
        preserve_camera_dir: false,
        include_sidecars: false,
    };
    assert_eq!(
        build_import_args(cfg, &std_empty, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "import",
            "--dry-run",
            "--",
            "--dry-run-card",
        ]
    );
    assert_eq!(
        build_import_args(cfg, &std_empty, false),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "import",
            "--yes",
            "--",
            "--dry-run-card",
        ]
    );

    // Import advanced mode: emits --layout, --event (not --subdir), --no-camera-dir, --no-sidecars
    let adv_full = ImportParams {
        source_dir: "-DCIM".into(),
        dst_storage_id: "ssd_hot_j".into(),
        subdir: "tsukuba".into(),
        advanced_mode: true,
        date_layout: "YYYY/MM/YYYY_MM_DD".into(),
        preserve_camera_dir: false,
        include_sidecars: false,
    };
    assert_eq!(
        build_import_args(cfg, &adv_full, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "import",
            "--to",
            "ssd_hot_j",
            "--layout",
            "YYYY/MM/YYYY_MM_DD",
            "--event",
            "tsukuba",
            "--no-camera-dir",
            "--no-sidecars",
            "--dry-run",
            "--",
            "-DCIM",
        ]
    );
    assert_eq!(
        build_import_args(cfg, &adv_full, false),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "import",
            "--to",
            "ssd_hot_j",
            "--layout",
            "YYYY/MM/YYYY_MM_DD",
            "--event",
            "tsukuba",
            "--no-camera-dir",
            "--no-sidecars",
            "--yes",
            "--",
            "-DCIM",
        ]
    );

    // Import advanced mode with empty layout/subdir and preserve/include enabled
    let adv_minimal = ImportParams {
        source_dir: r"L:\DCIM".into(),
        dst_storage_id: "".into(),
        subdir: "   ".into(),
        advanced_mode: true,
        date_layout: " ".into(),
        preserve_camera_dir: true,
        include_sidecars: true,
    };
    assert_eq!(
        build_import_args(cfg, &adv_minimal, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "import",
            "--dry-run",
            "--",
            r"L:\DCIM",
        ]
    );

    // Backup standard mode: empty storages and ignores advanced-only fields
    let bk_std = BackupParams {
        to_storage: " ".into(),
        from_storage: "".into(),
        advanced_mode: false,
        include_sidecars: false,
        limit: "50".into(),
        cooldown_every: 100,
        cooldown_secs: 5,
    };
    assert_eq!(
        build_backup_args(cfg, &bk_std, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "backup",
            "--dry-run",
        ]
    );
    assert_eq!(
        build_backup_args(cfg, &bk_std, false),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "backup",
            "--yes",
        ]
    );

    // Backup advanced mode: emits --no-sidecars, --limit, --cooldown-every/--cooldown-secs
    let bk_adv = BackupParams {
        to_storage: "nas_eagle".into(),
        from_storage: "ssd_hot_j".into(),
        advanced_mode: true,
        include_sidecars: false,
        limit: "200".into(),
        cooldown_every: 500,
        cooldown_secs: 10,
    };
    assert_eq!(
        build_backup_args(cfg, &bk_adv, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "backup",
            "ssd_hot_j",
            "--to",
            "nas_eagle",
            "--no-sidecars",
            "--limit",
            "200",
            "--cooldown-every",
            "500",
            "--cooldown-secs",
            "10",
            "--dry-run",
        ]
    );
    assert_eq!(
        build_backup_args(cfg, &bk_adv, false),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "backup",
            "ssd_hot_j",
            "--to",
            "nas_eagle",
            "--no-sidecars",
            "--limit",
            "200",
            "--cooldown-every",
            "500",
            "--cooldown-secs",
            "10",
            "--yes",
        ]
    );

    // Backup advanced mode with zero limit/cooldown and sidecars included omits those flags
    let bk_adv_zero = BackupParams {
        to_storage: "nas_eagle".into(),
        from_storage: "".into(),
        advanced_mode: true,
        include_sidecars: true,
        limit: "0".into(),
        cooldown_every: 100,
        cooldown_secs: 0,
    };
    assert_eq!(
        build_backup_args(cfg, &bk_adv_zero, true),
        vec![
            "--config",
            r"C:\test\wing-photovault.toml",
            "backup",
            "--to",
            "nas_eagle",
            "--dry-run",
        ]
    );
}

#[test]
fn cancel_before_child_registration_revokes_preview() {
    let runner = CommandRunner::default();
    {
        let mut state = runner.shared.lock().unwrap();
        state.running = true;
        state.preview_key = Some("backup".into());
    }
    runner.cancel(&egui::Context::default());
    let state = runner.shared.lock().unwrap();
    assert!(state.cancel_requested);
    assert!(state.preview_key.is_none());
}

#[test]
fn verifies_two_step_preview_key_and_exit_code() {
    let runner = CommandRunner::default();
    assert!(!runner.has_verified_preview("backup|key1"));

    {
        let mut g = runner.shared.lock().unwrap();
        g.running = false;
        g.exit_code = Some(0);
        g.preview_key = Some("backup|key1".to_string());
    }
    assert!(runner.has_verified_preview("backup|key1"));
    assert!(!runner.has_verified_preview("backup|key2"));

    {
        let mut g = runner.shared.lock().unwrap();
        g.exit_code = Some(1);
    }
    assert!(!runner.has_verified_preview("backup|key1"));
}

#[test]
fn strips_ansi_escape_sequences_cleanly() {
    let raw = "\x1b[2m2026-12-01T13:55:00Z\x1b[0m \x1b[32m INFO\x1b[0m wingpv: scan finished (100 files)\x1b[K\n";
    assert_eq!(
        strip_ansi_escapes(raw),
        "2026-12-01T13:55:00Z  INFO wingpv: scan finished (100 files)\n"
    );
    let osc = "\x1b]0;window title\x07OK\x1b]2;title2\x1b\\!";
    assert_eq!(strip_ansi_escapes(osc), "OK!");
}


#[test]
fn build_cli_command_prepends_protocol_arg_for_normal_preview_and_background_check() {
    let bin = Path::new("wingpv");
    let cfg = Path::new(r"C:\test\wing-photovault.toml");
    let cases: &[(&str, Vec<String>)] = &[
        (
            "normal",
            build_backup_args(cfg, &BackupParams::default(), false),
        ),
        (
            "preview",
            build_backup_args(cfg, &BackupParams::default(), true),
        ),
        ("background_check", build_simple_args(cfg, true, "check")),
    ];

    for (label, args) in cases {
        let cmd = build_cli_command(bin, args, None);
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv.first().map(String::as_str),
            Some(crate::CLI_PROTOCOL_ARG),
            "{label}: first arg must be protocol flag"
        );
        assert_eq!(&argv[1..], args.as_slice(), "{label}: remaining args mismatch");

        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs.contains(&("NO_COLOR".to_string(), Some("1".to_string()))));
        assert!(envs.contains(&("CLICOLOR".to_string(), Some("0".to_string()))));
    }
}

#[test]
fn runner_prevents_concurrent_spawn_and_clear_while_running() {
    let runner = CommandRunner::default();
    {
        let mut g = runner.shared.lock().unwrap();
        g.running = true;
        g.command_line = "wingpv existing".to_string();
        g.stdout = "keep-stdout".to_string();
        g.preview_key = Some("backup|existing".to_string());
    }

    // Attempted concurrent spawn is ignored without mutating running state
    runner.spawn(
        PathBuf::from("nonexistent-wingpv-bin"),
        vec!["check".into()],
        None,
        Some("other|key".into()),
        egui::Context::default(),
    );
    let snap = runner.snapshot();
    assert!(snap.running);
    assert_eq!(snap.command_line, "wingpv existing");
    assert_eq!(snap.stdout, "keep-stdout");
    assert_eq!(snap.preview_key.as_deref(), Some("backup|existing"));

    // clear() while running is a no-op
    runner.clear();
    assert_eq!(runner.snapshot().stdout, "keep-stdout");

    // Once finished, clear() resets logs and preview key
    runner.shared.lock().unwrap().running = false;
    runner.clear();
    let cleared = runner.snapshot();
    assert!(cleared.command_line.is_empty());
    assert!(cleared.stdout.is_empty());
    assert!(cleared.stderr.is_empty());
    assert!(cleared.preview_key.is_none());
}

#[test]
fn log_bounding_and_normalization_preserve_utf8_boundaries_and_cap_size() {
    let normalized = log::normalize_log_chunk(b"\x1b[32mOK\x1b[0m\r\nprogress 50%\rnext\n");
    assert_eq!(normalized, "OK\nprogress 50%\nnext\n");

    let mut target = String::new();
    let unit = "あいうえお12345\n"; // 3-byte UTF-8 chars + ASCII
    let repeats = (log::MAX_LOG_CHARS / unit.len()) + 50;
    for _ in 0..repeats {
        log::append_bounded(&mut target, unit);
    }
    log::append_bounded(&mut target, "TAIL_MARKER\n");

    assert!(target.len() <= log::MAX_LOG_CHARS);
    assert!(target.ends_with("TAIL_MARKER\n"));
}

#[test]
fn with_background_flag_and_job_id_marker_parsing() {
    let args = vec![
        "--config".to_string(),
        "wing-photovault.toml".to_string(),
        "scan".to_string(),
        "ssd_hot".to_string(),
    ];
    assert_eq!(
        with_background_flag(args.clone()),
        vec!["--config", "wing-photovault.toml", "--background", "scan", "ssd_hot"]
    );
    // Idempotent when already present
    assert_eq!(
        with_background_flag(with_background_flag(args)),
        vec!["--config", "wing-photovault.toml", "--background", "scan", "ssd_hot"]
    );
    // Never combined with --dry-run / -n
    let dry_run = vec![
        "--config".to_string(),
        "wing-photovault.toml".to_string(),
        "backup".to_string(),
        "--dry-run".to_string(),
    ];
    assert_eq!(with_background_flag(dry_run.clone()), dry_run);

    assert_eq!(
        process::parse_mini_ui_job_id_line(
            "WINGPV_MINI_UI_JOB_ID=0195aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee\r\n"
        ),
        Some("0195aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee")
    );
    assert_eq!(
        process::parse_mini_ui_job_id_line("WINGPV_MINI_UI_JOB_ID=   \n"),
        None
    );
    assert_eq!(
        process::parse_mini_ui_job_id_line("normal stderr log\n"),
        None
    );
}

#[test]
fn failed_cancel_resets_state_and_stale_control_failure_is_ignored() {
    let ctx = egui::Context::default();
    let runner = CommandRunner::default();
    let missing_bin = PathBuf::from("nonexistent-wingpv-control-bin-xyz");
    let cfg = PathBuf::from("wing-photovault.toml");

    // 1. Failed cancel for the active run resets cooperative_cancel_requested / cancel_requested
    {
        let mut g = runner.shared.lock().unwrap();
        g.running = true;
        g.run_generation = 1;
        g.active_job_id = Some("job-1".to_string());
        g.bin_path = Some(missing_bin.clone());
        g.config_path = Some(cfg.clone());
    }
    runner.cancel(&ctx);
    assert!(runner.snapshot().cooperative_cancel_requested);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while runner.snapshot().cooperative_cancel_requested && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let after_cancel_fail = runner.snapshot();
    assert!(!after_cancel_fail.cooperative_cancel_requested);
    assert!(after_cancel_fail.stderr.contains("協調中断要求"));
    assert!(!runner.shared.lock().unwrap().cancel_requested);

    // 2. Stale pause failure from run_generation 1 must not touch run_generation 2
    {
        let mut g = runner.shared.lock().unwrap();
        g.running = true;
        g.run_generation = 2;
        g.active_job_id = Some("job-2".to_string());
        g.pause_requested = true;
        g.cooperative_cancel_requested = true;
        g.cancel_requested = true;
        g.stderr.clear();
    }
    process::spawn_job_control_command(
        process::JobControlTarget {
            bin_path: missing_bin,
            config_path: cfg,
            work_dir: None,
            job_id: "job-1".to_string(),
            run_generation: 1,
        },
        "pause",
        "一時停止",
        Arc::clone(&runner.shared),
        ctx,
    );
    std::thread::sleep(std::time::Duration::from_millis(150));
    let after_stale = runner.snapshot();
    assert!(after_stale.pause_requested);
    assert!(after_stale.cooperative_cancel_requested);
    assert!(after_stale.stderr.is_empty());
}
