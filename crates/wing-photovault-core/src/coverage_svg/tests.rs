use super::*;

#[test]
fn renders_valid_coverage_svg_with_overlap_and_unbacked() {
    let input = CoverageSvgInput {
        title: "撮影 <A&B> \"機材\" '写真'".into(),
        subtitle: String::new(),
        metric: CoverageSvgMetric::Count,
        total_contents: 1000,
        total_bytes: 50_000_000_000,
        backed_up_contents: 900,
        backed_up_bytes: 45_000_000_000,
        backed_up_2plus_contents: 0,
        unbacked_contents: 100,
        unbacked_bytes: 5_000_000_000,
        local_overlap_contents: 250,
        local_overlap_bytes: 12_500_000_000,
        storages: vec![
            CoverageSvgStorage {
                storage_id: "nas_backup_eagle".into(),
                tier: "backup".into(),
                media_type: "hdd".into(),
                priority: 10,
                is_backup: true,
                present_contents: 900,
                total_bytes: 45_000_000_000,
            },
            CoverageSvgStorage {
                storage_id: "ssd_hot_g".into(),
                tier: "hot".into(),
                media_type: "nvme".into(),
                priority: 100,
                is_backup: false,
                present_contents: 250,
                total_bytes: 12_500_000_000,
            },
            CoverageSvgStorage {
                storage_id: "hdd_archive_f".into(),
                tier: "archive".into(),
                media_type: "hdd".into(),
                priority: 30,
                is_backup: false,
                present_contents: 500,
                total_bytes: 25_000_000_000,
            },
        ],
        segments: vec![
            CoverageSvgSegment {
                storage_ids: vec!["nas_backup_eagle".into(), "ssd_hot_g".into()],
                content_count: 150,
                total_bytes: 7_500_000_000,
                has_backup: true,
                backup_domains: 1,
                local_copy_count: 1,
            },
            CoverageSvgSegment {
                storage_ids: vec![
                    "hdd_archive_f".into(),
                    "nas_backup_eagle".into(),
                    "ssd_hot_g".into(),
                ],
                content_count: 250,
                total_bytes: 12_500_000_000,
                has_backup: true,
                backup_domains: 1,
                local_copy_count: 2,
            },
            CoverageSvgSegment {
                storage_ids: vec!["ssd_hot_g".into()],
                content_count: 100,
                total_bytes: 5_000_000_000,
                has_backup: false,
                backup_domains: 0,
                local_copy_count: 1,
            },
        ],
    };

    let svg = render_coverage_svg(&input);
    assert!(svg.starts_with("<?xml version=\"1.0\""));
    assert!(svg.contains("撮影 &lt;A&amp;B&gt; &quot;機材&quot; &apos;写真&apos;"));
    assert!(!svg.contains("<A&B>"));
    assert!(svg.contains("nas_backup_eagle"));
    assert!(svg.contains("#e53935")); // unbacked red
    assert!(svg.contains("#f59e0b")); // local overlap amber strip
    assert!(svg.contains("未バックアップ"));
    assert!(svg.contains("ファイル数基準"));
    assert!(svg.trim_end().ends_with("</svg>"));
}

#[test]
fn format_bytes_preserves_units_and_rounding() {
    for (bytes, expected) in [
        (1_023, "1023 B"),
        (1_024, "1.00 KB"),
        (1 << 20, "1.00 MB"),
        (1 << 40, "1.00 TB"),
    ] {
        assert_eq!(format_bytes(bytes), expected, "{bytes}");
    }
}
