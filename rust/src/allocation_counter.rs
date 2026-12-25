//! Per-thread heap accounting for allocation regressions, disabled outside a measured scope.
//! Also a global peak of live bytes across enrolled threads (e.g. a measured Rayon pool),
//! or across every thread of the process.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};
use std::sync::Mutex;

/// What one thread allocated inside [`measure`].
#[derive(Clone, Copy, Default)]
pub(crate) struct Usage {
    /// Bytes requested by allocations and reallocations.
    pub bytes: usize,
    /// Number of allocations and reallocations.
    pub calls: usize,
    /// Peak of bytes held at once; frees of memory allocated before count against it.
    pub peak: usize,
    live: isize,
}

thread_local! {
    static USAGE: Cell<Option<Usage>> = const { Cell::new(None) };
    static PEAK_ENROLLED: Cell<bool> = const { Cell::new(false) };
}

const PEAK_OFF: u8 = 0;
const PEAK_ENROLLED_THREADS: u8 = 1;
const PEAK_ALL_THREADS: u8 = 2;
static PEAK_MODE: AtomicU8 = AtomicU8::new(PEAK_OFF);
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);
static PEAK_SESSION: Mutex<()> = Mutex::new(());

struct CountingAllocator;
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// `bytes` is `None` for a free.
fn record(bytes: Option<usize>, delta: isize) {
    let _ = USAGE.try_with(|usage| {
        if let Some(mut now) = usage.get() {
            if let Some(bytes) = bytes {
                now.bytes = now.bytes.saturating_add(bytes);
                now.calls += 1;
            }
            now.live = now.live.saturating_add(delta);
            now.peak = now.peak.max(now.live.max(0) as usize);
            usage.set(Some(now));
        }
    });
    record_live(delta);
}

fn record_live(delta: isize) {
    let counted = match PEAK_MODE.load(Ordering::Relaxed) {
        PEAK_OFF => false,
        PEAK_ALL_THREADS => true,
        _ => PEAK_ENROLLED.try_with(Cell::get).unwrap_or(false),
    };
    if !counted {
        return;
    }
    let live = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
    if delta > 0 {
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(Some(layout.size()), layout.size() as isize);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(Some(layout.size()), layout.size() as isize);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(Some(new_size), new_size as isize - layout.size() as isize);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record(None, -(layout.size() as isize));
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// Runs `run` and returns what the calling thread allocated inside it.
pub(crate) fn measure<T>(run: impl FnOnce() -> T) -> (T, Usage) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            USAGE.with(|usage| usage.set(None));
        }
    }
    USAGE.with(|usage| {
        assert!(usage.get().is_none(), "nested allocation measurement");
        usage.set(Some(Usage::default()));
    });
    let _reset = Reset;
    let result = run();
    let usage = USAGE.with(|usage| usage.get().unwrap());
    (result, usage)
}

pub(crate) fn allocated<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let (result, usage) = measure(run);
    (result, usage.bytes)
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
    peak_session(PEAK_ENROLLED_THREADS, run)
}

/// [`peak_live_bytes`] over every thread of the process, e.g. pools the test does not own.
/// Other tests' allocations count too, so measure with nothing else running.
pub(crate) fn peak_live_bytes_all_threads<T>(run: impl FnOnce() -> T) -> (T, usize) {
    peak_session(PEAK_ALL_THREADS, run)
}

fn peak_session<T>(mode: u8, run: impl FnOnce() -> T) -> (T, usize) {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            PEAK_MODE.store(PEAK_OFF, Ordering::SeqCst);
            PEAK_ENROLLED.with(|enrolled| enrolled.set(self.0));
        }
    }
    let _session = PEAK_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _reset = Reset(PEAK_ENROLLED.with(|enrolled| enrolled.replace(true)));
    LIVE.store(0, Ordering::SeqCst);
    PEAK.store(0, Ordering::SeqCst);
    PEAK_MODE.store(mode, Ordering::SeqCst);
    let result = run();
    PEAK_MODE.store(PEAK_OFF, Ordering::SeqCst);
    let peak = PEAK.load(Ordering::SeqCst).max(0) as usize;
    (result, peak)
}
