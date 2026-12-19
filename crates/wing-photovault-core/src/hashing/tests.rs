use super::*;
use std::io::Write;
use tempfile::NamedTempFile;

#[test]
fn hashes_blake3_and_sha256_consistently() {
    let mut tmp = NamedTempFile::new().unwrap();
    let data = b"WING PhotoVault test payload 1234567890";
    tmp.write_all(data).unwrap();

    let b3 = hash_file(tmp.path(), HashAlgorithm::Blake3, true).unwrap();
    assert_eq!(b3.bytes_read, data.len() as u64);
    assert_eq!(b3.hash_hex, blake3::hash(data).to_hex().to_string());
    assert!(b3.partial_hash.is_some());

    let s256 = hash_file(tmp.path(), HashAlgorithm::Sha256, false).unwrap();
    assert_eq!(s256.bytes_read, data.len() as u64);
    assert_eq!(s256.hash_hex.len(), 64);
    assert!(s256.partial_hash.is_none());
}
