use super::*;

fn test_tempdir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wingpv-mini-ui-single-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create tempdir");
    dir
}

#[test]
fn single_instance_blocks_second_acquire_and_releases_on_drop() {
    let dir = test_tempdir("lock");
    let lock_a = dir.join("nested").join("instance-a.lock");
    let lock_b = dir.join("instance-b.lock");

    let guard_a = SingleInstanceGuard::acquire_at(&lock_a).expect("first acquire must succeed");

    let second = SingleInstanceGuard::acquire_at(&lock_a);
    assert!(matches!(second, Err(SingleInstanceError::AlreadyRunning { .. })));

    // Distinct lock path must succeed concurrently.
    let guard_b = SingleInstanceGuard::acquire_at(&lock_b).expect("distinct lock must succeed");
    drop(guard_b);

    // Dropping the first guard must allow re-acquiring lock_a.
    drop(guard_a);
    let reacquired =
        SingleInstanceGuard::acquire_at(&lock_a).expect("re-acquire after drop must succeed");
    drop(reacquired);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn default_lock_path_is_non_empty_and_ends_with_lock_ext() {
    let path = SingleInstanceGuard::default_lock_path();
    assert_eq!(path.extension().and_then(|s| s.to_str()), Some("lock"));
    assert!(path.file_name().is_some());
}
