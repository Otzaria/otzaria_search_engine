//! Per-thread heap accounting for allocation regressions, disabled outside a measured scope.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
    // Bytes allocated minus freed inside the scope, and its maximum.
    static LIVE: Cell<Option<(isize, isize)>> = const { Cell::new(None) };
}

struct CountingAllocator;
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn record(bytes: usize) {
    let _ = ALLOCATED.try_with(|count| {
        if let Some(total) = count.get() {
            count.set(Some(total.saturating_add(bytes)));
        }
    });
}

fn record_live(delta: isize) {
    let _ = LIVE.try_with(|live| {
        if let Some((now, peak)) = live.get() {
            let now = now.saturating_add(delta);
            live.set(Some((now, peak.max(now))));
        }
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        record_live(layout.size() as isize);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        record_live(layout.size() as isize);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        record_live(new_size as isize - layout.size() as isize);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_live(-(layout.size() as isize));
        unsafe { System.dealloc(ptr, layout) }
    }
}

pub(crate) fn allocated<T>(run: impl FnOnce() -> T) -> (T, usize) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ALLOCATED.with(|count| count.set(None));
        }
    }
    ALLOCATED.with(|count| {
        assert!(count.get().is_none(), "nested allocation measurement");
        count.set(Some(0));
    });
    let _reset = Reset;
    let result = run();
    let bytes = ALLOCATED.with(|count| count.get().unwrap());
    (result, bytes)
}

/// Like [`allocated`], plus the peak of bytes held at once inside `run` (frees of memory
/// allocated before it count against the peak, never below zero).
pub(crate) fn allocated_with_peak<T>(run: impl FnOnce() -> T) -> (T, usize, usize) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            LIVE.with(|live| live.set(None));
        }
    }
    LIVE.with(|live| {
        assert!(live.get().is_none(), "nested allocation measurement");
        live.set(Some((0, 0)));
    });
    let _reset = Reset;
    let (result, total) = allocated(run);
    let peak = LIVE.with(|live| live.get().unwrap().1);
    (result, total, peak as usize)
}
