use super::*;

#[test]
fn parses_wingpv_check_json_payload() {
    let sample = r#"{
            "db_path": "./wing-photovault.db",
            "total_assets": 220451,
            "total_contents": 420019,
            "total_bytes": 10248191152000,
            "backed_up_contents": 419000,
            "backed_up_percent": 99.75,
            "backed_up_2plus_contents": 200000,
            "backed_up_2plus_percent": 47.61,
            "unbacked_contents": 1019,
            "unbacked_bytes": 42949672960,
            "unbacked_by_storage": [
                {"storage_id": "ssd_hot_j", "contents": 1019, "bytes": 42949672960}
            ],
            "missing_files": 3,
            "recent_failed_journal": 1,
            "incomplete_journal": 0,
            "storages": [
                {
                    "storage_id": "ssd_hot_j",
                    "tier": "hot",
                    "media_type": "nvme",
                    "access_mode": "managed",
                    "backup_mode": "none",
                    "online": true,
                    "present_files": 12000,
                    "missing_files": 0,
                    "present_bytes": 536870912000,
                    "root_path": "J:\\Pictures"
                }
            ],
            "recommendations": [
                {
                    "command": "wingpv backup",
                    "reason": "未バックアップ 1019 件を同期"
                }
            ]
        }"#;

    let report = parse_check_json(sample).expect("valid check JSON");
    assert_eq!(report.total_assets, 220451);
    assert_eq!(report.unbacked_contents, 1019);
    assert_eq!(report.storages.len(), 1);
    assert!(report.storages[0].online);
    assert_eq!(report.recommendations[0].command, "wingpv backup");
    assert_eq!(human_bytes(report.unbacked_bytes), "40.00 GiB");
}

#[test]
fn human_bytes_preserves_units_and_rounding() {
    for (bytes, expected) in [
        (0, "0 B"),
        (1_000, "1000 B"),
        (1_023, "1023 B"),
        (1_024, "1.0 KiB"),
        (1_536, "1.5 KiB"),
        (1_048_575, "1024.0 KiB"),
        (1 << 20, "1.0 MiB"),
        (1 << 30, "1.00 GiB"),
        (1 << 40, "1.00 TiB"),
    ] {
        assert_eq!(human_bytes(bytes), expected, "{bytes}");
    }
}
