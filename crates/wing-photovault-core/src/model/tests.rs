use super::*;

#[test]
fn classifies_sidecars_and_extracts_parent_stems() {
    assert_eq!(classify_extension(".avi"), (MediaKind::Video, "avi"));
    assert_eq!(classify_extension(".xmp"), (MediaKind::Other, "xmp"));
    assert_eq!(classify_extension(".thm"), (MediaKind::Other, "thm"));
    assert!(is_sidecar_extension(".xmp"));
    assert!(is_sidecar_extension(".thm"));
    assert!(!is_sidecar_extension(".cr3"));

    assert_eq!(
        sidecar_parent_stem("MVI_0027.AVI.xmp").as_deref(),
        Some("MVI_0027")
    );

    assert_eq!(
        sidecar_parent_stem("IMG_0001.xmp").as_deref(),
        Some("IMG_0001")
    );
    assert_eq!(
        sidecar_parent_stem("CRW_0123.THM").as_deref(),
        Some("CRW_0123")
    );
    assert_eq!(
        sidecar_parent_stem("IMG_0001.CR3.xmp").as_deref(),
        Some("IMG_0001")
    );
    assert_eq!(
        sidecar_parent_stem("MVI_0042.MOV.XMP").as_deref(),
        Some("MVI_0042")
    );
    assert_eq!(sidecar_parent_stem("IMG_0001.CR3"), None);
    assert_eq!(sidecar_parent_stem(".xmp"), None);
}
