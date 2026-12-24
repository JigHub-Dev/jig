//! glibc keeps its thresholds where the server put them. A process of its own: they are its
//! allocator's.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use std::hint::black_box;

#[test]
fn a_big_block_is_still_mapped_by_itself_after_one_was_freed() {
    jig_fs::limit_heap_arenas();
    // Left alone, glibc raises its threshold past the size of the first block freed.
    drop(black_box(vec![1u8; 2 << 20]));
    // SAFETY: `mallinfo2` only reads the counts of the allocator.
    let before = unsafe { libc::mallinfo2() }.hblks;
    let block = black_box(vec![1u8; 2 << 20]);
    // SAFETY: as above.
    assert!(unsafe { libc::mallinfo2() }.hblks > before);
    drop(block);
}
