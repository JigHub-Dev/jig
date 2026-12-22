//! A test binary of its own: `clone_totals` counts for the whole process, so nothing else may clone
//! while it is read.

/// Whatever the filesystem (reflink or plain copy), the file keeps its mode and mtime.
#[cfg(target_os = "linux")]
#[test]
fn linux_copy_keeps_mtime_mode_and_tallies() {
    use std::os::unix::fs::PermissionsExt;

    use jig_fs::{clone_or_copy_file, clone_totals};

    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    std::fs::write(&a, "x").unwrap();
    std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o750)).unwrap();
    jig_fs::set_mtime_ns(&a, 1_600_000_000_123_456_789).unwrap();
    let before = clone_totals();
    let cloned = clone_or_copy_file(&a, &b).unwrap();
    let after = clone_totals();
    assert_eq!(after.cloned - before.cloned, u64::from(cloned));
    assert_eq!(after.copied - before.copied, u64::from(!cloned));
    let st = jig_fs::lstat(&b).unwrap();
    assert_eq!(st.mtime_ns, 1_600_000_000_123_456_789);
    assert_eq!(st.mode, 0o750);
}
