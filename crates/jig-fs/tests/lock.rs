//! A test binary of its own because nothing in it starts processes: a child forked by a neighbour
//! holds a copy of the locked descriptor until its `exec`, and the lock would outlive the `drop`.

use std::fs::File;

use jig_fs::try_lock_exclusive;

#[test]
fn lock_is_exclusive_per_descriptor() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("lock");
    let a = File::create(&p).unwrap();
    let b = File::open(&p).unwrap();
    assert!(try_lock_exclusive(&a).unwrap());
    assert!(!try_lock_exclusive(&b).unwrap());
    drop(a);
    assert!(try_lock_exclusive(&b).unwrap());
}
