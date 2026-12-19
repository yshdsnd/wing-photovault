use super::*;

#[test]
fn builds_expected_ingest_relative_paths() {
    let p1 = build_ingest_rel_path(
        IngestDateLayout::YearYmdUnderscore,
        Some("2026-11-28T09:15:00"),
        0,
        None,
        "1M5A1060.CR3",
    );
    assert_eq!(p1, "2026/2026_11_28/1M5A1060.CR3");

    let p2 = build_ingest_rel_path(
        IngestDateLayout::YearYmdUnderscore,
        Some("2026-11-28T09:15:00"),
        0,
        Some("haneda"),
        "1M5A1060.CR3",
    );
    assert_eq!(p2, "2026/2026_11_28_haneda/1M5A1060.CR3");

    let p3 = build_ingest_rel_path(
        IngestDateLayout::YearMonthYmdUnderscore,
        Some("2026-11-28T09:15:00"),
        0,
        None,
        "1M5A1060.JPG",
    );
    assert_eq!(p3, "2026/11/2026_11_28/1M5A1060.JPG");

    let p4 = build_ingest_rel_path(
        IngestDateLayout::YmdHyphen,
        Some("2026-11-28T09:15:00"),
        0,
        None,
        "1M5A1060.JPG",
    );
    assert_eq!(p4, "2026-11-28/1M5A1060.JPG");

    assert!(sanitize_subdir_suffix("../escape").is_err());
    assert!(sanitize_subdir_suffix("a/b").is_err());
    assert_eq!(sanitize_subdir_suffix("haneda").unwrap(), "haneda");

    assert_eq!(
        extract_camera_subdir("100EOSR5/076A0001.CR3", Some("DCIM")).as_deref(),
        Some("100EOSR5")
    );
    assert_eq!(
        extract_camera_subdir("DCIM/101EOSR5/076A0001.CR3", None).as_deref(),
        Some("101EOSR5")
    );
    assert_eq!(
        extract_camera_subdir("076A0001.CR3", Some("100EOSR6")).as_deref(),
        Some("100EOSR6")
    );
    assert_eq!(extract_camera_subdir("076A0001.CR3", Some("DCIM")), None);
    assert_eq!(extract_camera_subdir("../evil/076A0001.CR3", None), None);

    let p5 = build_ingest_rel_path_with_camera_dir(
        IngestDateLayout::YearYmdUnderscore,
        Some("2026-11-29T10:00:00"),
        0,
        Some("tsuiki"),
        Some("100EOSR5"),
        "076A0001.CR3",
    );
    assert_eq!(p5, "2026/2026_11_29_tsuiki/100EOSR5/076A0001.CR3");
}
