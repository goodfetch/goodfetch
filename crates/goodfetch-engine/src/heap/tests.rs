#![expect(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "the counts are std statics, which tests on several std threads move (ADR 0060)"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::AtomicPtr;
use std::sync::{Arc, Barrier, Mutex};

use super::{Counting, live};

/// The system allocator, counted, as an executable installs its own.
static COUNTED: Counting<System> = Counting::new(System);

/// One test at a time moves the count, which every test of the process
/// shares: under Miri they run in one process.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The bytes counted now, once something was.
fn counted() -> u64 {
    live().expect("a counted allocation was made")
}

/// Allocates `size` bytes through [`COUNTED`], so that the count starts.
fn allocate(size: usize) -> (*mut u8, Layout) {
    let layout = Layout::from_size_align(size, 8).unwrap();
    // SAFETY: the layout's size is not zero.
    let block = unsafe { COUNTED.alloc(layout) };
    assert!(!block.is_null());
    (block, layout)
}

fn free((block, layout): (*mut u8, Layout)) {
    // SAFETY: `block` was allocated by `COUNTED` with `layout`, once.
    unsafe { COUNTED.dealloc(block, layout) };
}

#[test]
fn a_block_counts_its_bytes_from_its_allocation_to_its_free() {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    free(allocate(8));
    let before = counted();

    let block = allocate(1000);
    let allocated = counted();
    let layout = Layout::from_size_align(24, 8).unwrap();
    // SAFETY: the layout's size is not zero.
    let zeroed = unsafe { COUNTED.alloc_zeroed(layout) };
    assert!(!zeroed.is_null());
    let with_zeroed = counted();
    // SAFETY: `block` was allocated by `COUNTED` with its layout, and the
    // new size is not zero.
    let grown = unsafe { COUNTED.realloc(block.0, block.1, 3000) };
    assert!(!grown.is_null());
    let after_growth = counted();
    // SAFETY: `zeroed` was allocated by `COUNTED` with `layout`, once.
    unsafe { COUNTED.dealloc(zeroed, layout) };
    free((grown, Layout::from_size_align(3000, 8).unwrap()));

    assert_eq!(
        (
            allocated - before,
            with_zeroed - before,
            after_growth - before,
            counted()
        ),
        (1000, 1024, 3024, before)
    );
}

#[test]
fn a_block_freed_by_another_thread_than_its_own_leaves_nothing_counted() {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    free(allocate(8));
    let before = counted();

    // Each thread ends before the count is read: what a thread counted
    // stays counted once it is gone.
    let (block, layout) = std::thread::spawn(|| {
        let (block, layout) = allocate(4096);
        (AtomicPtr::new(block), layout)
    })
    .join()
    .unwrap();
    let held = counted();
    std::thread::spawn(move || free((block.into_inner(), layout)))
        .join()
        .unwrap();

    assert_eq!((held - before, counted()), (4096, before));
}

#[test]
#[cfg_attr(miri, ignore = "starts more threads than Miri runs in a test's time")]
fn threads_past_the_slots_are_counted_too() {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    free(allocate(8));
    let before = counted();

    let blocks: Vec<(AtomicPtr<u8>, Layout)> = (0..super::SLOTS + 64)
        .map(|_| {
            std::thread::spawn(|| {
                let (block, layout) = allocate(16);
                (AtomicPtr::new(block), layout)
            })
            .join()
            .unwrap()
        })
        .collect();
    let held = counted();
    for (block, layout) in blocks {
        free((block.into_inner(), layout));
    }

    assert_eq!(
        (held - before, counted()),
        (16 * (super::SLOTS as u64 + 64), before)
    );
}

#[test]
fn realloc_shrink_and_null_allocations_keep_the_live_count_exact() {
    struct AlwaysNull;

    // SAFETY: returning null from allocation functions is permitted by `GlobalAlloc`.
    unsafe impl GlobalAlloc for AlwaysNull {
        unsafe fn alloc(&self, _layout: Layout) -> *mut u8 {
            std::ptr::null_mut()
        }

        unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
    }

    let _one = ONE_AT_A_TIME.lock().unwrap();
    free(allocate(8));
    let before = counted();

    let failing = Counting::new(AlwaysNull);
    let layout = Layout::from_size_align(64, 8).unwrap();
    // SAFETY: layout size is non-zero.
    assert!(unsafe { failing.alloc(layout) }.is_null());
    // SAFETY: layout size is non-zero.
    assert!(unsafe { failing.alloc_zeroed(layout) }.is_null());
    assert_eq!(counted(), before);

    let block = allocate(2048);
    let grown_layout = Layout::from_size_align(4096, 8).unwrap();
    // SAFETY: `block` came from `COUNTED` and `4096` is non-zero.
    let grown = unsafe { COUNTED.realloc(block.0, block.1, 4096) };
    assert!(!grown.is_null());
    let after_grow = counted();

    // SAFETY: `grown` came from `COUNTED` with `grown_layout` and `512` is non-zero.
    let shrunk = unsafe { COUNTED.realloc(grown, grown_layout, 512) };
    assert!(!shrunk.is_null());
    let after_shrink = counted();

    free((shrunk, Layout::from_size_align(512, 8).unwrap()));

    assert_eq!(
        (after_grow - before, after_shrink - before, counted()),
        (4096, 512, before)
    );
}

#[test]
#[cfg_attr(miri, ignore = "starts more threads than Miri runs in a test's time")]
fn concurrent_threads_past_the_slots_keep_the_shared_count_exact() {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    free(allocate(8));
    // Ensure the per-thread table is saturated so every worker thread below
    // counts on `SHARED`.
    for _ in 0..super::SLOTS {
        std::thread::spawn(|| free(allocate(16))).join().unwrap();
    }
    let before = counted();

    let workers = 8;
    let rounds = 200;
    let barrier = Arc::new(Barrier::new(workers));
    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let mut held = Vec::with_capacity(rounds);
                for _ in 0..rounds {
                    let block = allocate(64);
                    // SAFETY: `block` came from `COUNTED` and `128` is non-zero.
                    let grown = unsafe { COUNTED.realloc(block.0, block.1, 128) };
                    assert!(!grown.is_null());
                    held.push((grown, Layout::from_size_align(128, 8).unwrap()));
                }
                barrier.wait();
                let mid = counted();
                barrier.wait();
                for entry in held {
                    free(entry);
                }
                mid
            })
        })
        .collect();

    let mids: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let expected_peak = (workers * rounds * 128) as u64;
    for mid in mids {
        assert_eq!(mid - before, expected_peak);
    }
    assert_eq!(counted(), before);
}
