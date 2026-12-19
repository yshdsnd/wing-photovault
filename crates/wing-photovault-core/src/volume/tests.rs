use super::*;

#[test]
fn verifies_volume_id_marker_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // No expected volume_id -> unconstrained OK
    assert_eq!(
        verify_volume_identity(root, None),
        VolumeCheck::Unconstrained { detected: None }
    );

    // Expected configured, marker missing -> MissingMarker (Fail Closed)
    assert_eq!(
        verify_volume_identity(root, Some("hdd-archive-01")),
        VolumeCheck::MissingMarker {
            expected: "hdd-archive-01".into()
        }
    );

    // Write matching marker -> Matched
    fs::write(root.join(VOLUME_ID_FILENAME), "hdd-archive-01\n").unwrap();
    assert_eq!(
        verify_volume_identity(root, Some("hdd-archive-01")),
        VolumeCheck::Matched("hdd-archive-01".into())
    );

    // Different drive mounted -> Mismatch (Fail Closed)
    assert_eq!(
        verify_volume_identity(root, Some("hdd-archive-02")),
        VolumeCheck::Mismatch {
            expected: "hdd-archive-02".into(),
            found: "hdd-archive-01".into()
        }
    );
}
