use super::*;
use std::fs;
use tempfile::tempdir;

#[test]
fn diagnoses_zero_filled_and_truncated_files_and_valid_containers() {
    let dir = tempdir().unwrap();

    // 1. All-zero CR2 (classic bit-rot / failed copy)
    let zero_cr2 = dir.path().join("broken.cr2");
    fs::write(&zero_cr2, vec![0u8; 8192]).unwrap();
    let rep = diagnose_file_on_disk(&zero_cr2, Some(8192), None, false);
    assert_eq!(rep.verdict, FileHealthVerdict::Corrupt);
    assert!(rep.zero_filled_head);
    assert_eq!(rep.format_ok, Some(false));

    // 2. Truncated JPEG (missing FF D9)
    let trunc_jpg = dir.path().join("trunc.jpg");
    fs::write(&trunc_jpg, [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46]).unwrap();
    let rep2 = diagnose_file_on_disk(&trunc_jpg, None, None, false);
    assert_eq!(rep2.verdict, FileHealthVerdict::Corrupt);
    assert_eq!(rep2.format_ok, Some(false));

    // 3. Valid minimal CR3 (ftyp box)
    let valid_cr3 = dir.path().join("ok.cr3");
    let mut cr3_bytes = Vec::new();
    cr3_bytes.extend_from_slice(&16u32.to_be_bytes());
    cr3_bytes.extend_from_slice(b"ftypcrx \x00\x00\x00\x01");
    fs::write(&valid_cr3, &cr3_bytes).unwrap();
    let h = hash_file(&valid_cr3, HashAlgorithm::Blake3, false).unwrap();
    let rep3 = diagnose_file_on_disk(
        &valid_cr3,
        Some(cr3_bytes.len() as u64),
        Some((HashAlgorithm::Blake3, &h.hash_hex)),
        true,
    );
    assert_eq!(rep3.format_ok, Some(true));
    assert_eq!(rep3.hash_matches, Some(true));
    assert_eq!(rep3.size_matches, Some(true));

    // 4. Hash mismatch detection
    let rep_bad_hash = diagnose_file_on_disk(
        &valid_cr3,
        Some(cr3_bytes.len() as u64),
        Some((HashAlgorithm::Blake3, "0000000000000000")),
        true,
    );
    assert_eq!(rep_bad_hash.verdict, FileHealthVerdict::HashMismatch);
    assert_eq!(rep_bad_hash.hash_matches, Some(false));

    // 5. first_diff_offset
    let f1 = dir.path().join("a.bin");
    let f2 = dir.path().join("b.bin");
    fs::write(&f1, b"hello world!").unwrap();
    fs::write(&f2, b"hello World!").unwrap();
    assert_eq!(first_diff_offset(&f1, &f2).unwrap(), Some(6));
    assert_eq!(first_diff_offset(&f1, &f1).unwrap(), None);

    // 6. Valid minimal JPEG with EXIF APP1 block: diagnose must pass dotless extension
    //    to extract_native and report exif_ok=Some(true) and verdict=Ok.
    let exif_jpg = dir.path().join("exif_ok.jpg");
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II\x2A\x00"); // little-endian TIFF
    tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset = 8
    tiff.extend_from_slice(&1u16.to_le_bytes()); // 1 IFD0 entry: Model (0x0110)
    tiff.extend_from_slice(&0x0110u16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
    let model = b"Canon EOS R5m2\0";
    tiff.extend_from_slice(&(model.len() as u32).to_le_bytes());
    tiff.extend_from_slice(&26u32.to_le_bytes()); // value offset = 8 + 2 + 12 + 4 = 26
    tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
    tiff.extend_from_slice(model);

    let mut app1 = Vec::new();
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let app1_len = (app1.len() + 2) as u16;

    let mut jpg = Vec::new();
    jpg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
    jpg.extend_from_slice(&app1_len.to_be_bytes());
    jpg.extend_from_slice(&app1);
    jpg.extend_from_slice(&[0xFF, 0xD9]);
    fs::write(&exif_jpg, &jpg).unwrap();

    let h_jpg = hash_file(&exif_jpg, HashAlgorithm::Blake3, false).unwrap();
    let rep_exif = diagnose_file_on_disk(
        &exif_jpg,
        Some(jpg.len() as u64),
        Some((HashAlgorithm::Blake3, &h_jpg.hash_hex)),
        true,
    );
    assert_eq!(rep_exif.verdict, FileHealthVerdict::Ok, "issues={:?}", rep_exif.issues);
    assert_eq!(rep_exif.format_ok, Some(true));
    assert_eq!(rep_exif.exif_ok, Some(true));
    assert_eq!(rep_exif.hash_matches, Some(true));
}
