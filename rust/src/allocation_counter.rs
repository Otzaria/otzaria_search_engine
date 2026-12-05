//! Per-thread heap accounting for allocation regressions, disabled outside a measured scope.
//! Also a global peak of live bytes across enrolled threads (e.g. a measured Rayon pool).
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
    static PEAK_ENROLLED: Cell<bool> = const { Cell::new(false) };
}

static PEAK_ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);
static PEAK_SESSION: Mutex<()> = Mutex::new(());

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
    if !PEAK_ACTIVE.load(Ordering::Relaxed) || !PEAK_ENROLLED.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let live = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
    if delta > 0 {
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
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

/// Counts this thread in [`peak_live_bytes`], e.g. from a measured Rayon
/// pool's `start_handler`. Threads never enrolled (other tests) are ignored.
pub(crate) fn enroll_thread_for_peak() {
    PEAK_ENROLLED.with(|enrolled| enrolled.set(true));
}

/// Runs `run` and returns the peak of bytes allocated and not yet freed by
/// enrolled threads (the calling one included) since it started.
/// Measurements are serialized process-wide.
pub(crate) fn peak_live_bytes<T>(run: impl FnOnce() -> T) -> (T, usize) {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            PEAK_ACTIVE.store(false, Ordering::SeqCst);
            PEAK_ENROLLED.with(|enrolled| enrolled.set(self.0));
        }
    }
    let _session = PEAK_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _reset = Reset(PEAK_ENROLLED.with(|enrolled| enrolled.replace(true)));
    LIVE.store(0, Ordering::SeqCst);
    PEAK.store(0, Ordering::SeqCst);
    PEAK_ACTIVE.store(true, Ordering::SeqCst);
    let result = run();
    PEAK_ACTIVE.store(false, Ordering::SeqCst);
    let peak = PEAK.load(Ordering::SeqCst).max(0) as usize;
    (result, peak)
}
