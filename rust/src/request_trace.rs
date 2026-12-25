//! An opt-in trace of engine requests: per stage timings, cache hits and misses, and how
//! long a cancelled request ran after its cancel. Off by default; while off, every probe
//! is one relaxed load, with no clock read, allocation or lock.
//!
//! A lexical call is traced from [`LexicalCancellations::begin`] to the drop of its
//! request, under its `cancel_request_id`; the threads it enters carry its trace. A
//! semantic search records the timings it already measures. Finished traces go to a ring
//! of [`CAPACITY`] records, oldest dropped first.
//!
//! [`LexicalCancellations::begin`]: crate::lexical_cancellation::LexicalCancellations::begin

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::panic::Location;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

/// Finished traces kept until taken.
pub(crate) const CAPACITY: usize = 256;

static ENABLED: AtomicBool = AtomicBool::new(false);
static SEQ: AtomicU64 = AtomicU64::new(0);
static RING: Mutex<Ring> = Mutex::new(Ring {
    records: VecDeque::new(),
    dropped: 0,
});

const UNSET: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// From the start of the call to its first other stage.
    Plan,
    Count,
    Collect,
    HighlightPrep,
    HighlightPattern,
    Hydrate,
    Emit,
    // A semantic search's own timings.
    SemanticLexical,
    Semantic,
    Embed,
    Scan,
    Resolve,
    Fuse,
    SemanticHydrate,
    Page,
}

const STAGES: [Stage; 15] = [
    Stage::Plan,
    Stage::Count,
    Stage::Collect,
    Stage::HighlightPrep,
    Stage::HighlightPattern,
    Stage::Hydrate,
    Stage::Emit,
    Stage::SemanticLexical,
    Stage::Semantic,
    Stage::Embed,
    Stage::Scan,
    Stage::Resolve,
    Stage::Fuse,
    Stage::SemanticHydrate,
    Stage::Page,
];

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Plan => "plan",
            Stage::Count => "count",
            Stage::Collect => "collect",
            Stage::HighlightPrep => "highlight_prep",
            Stage::HighlightPattern => "highlight_pattern",
            Stage::Hydrate => "hydrate",
            Stage::Emit => "emit",
            Stage::SemanticLexical => "semantic_lexical",
            Stage::Semantic => "semantic",
            Stage::Embed => "embed",
            Stage::Scan => "scan",
            Stage::Resolve => "resolve",
            Stage::Fuse => "fuse",
            Stage::SemanticHydrate => "semantic_hydrate",
            Stage::Page => "page",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cache {
    Plan,
    Terms,
    Page,
    Total,
    BookCounts,
    Groups,
    HighlightPattern,
}

const CACHES: [Cache; 7] = [
    Cache::Plan,
    Cache::Terms,
    Cache::Page,
    Cache::Total,
    Cache::BookCounts,
    Cache::Groups,
    Cache::HighlightPattern,
];

impl Cache {
    fn name(self) -> &'static str {
        match self {
            Cache::Plan => "plan",
            Cache::Terms => "terms",
            Cache::Page => "page",
            Cache::Total => "total",
            Cache::BookCounts => "book_counts",
            Cache::Groups => "groups",
            Cache::HighlightPattern => "highlight_pattern",
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Trace>>> = const { RefCell::new(None) };
    /// Stages running on this thread, so a nested probe of one does not count twice.
    static ACTIVE: Cell<u32> = const { Cell::new(0) };
    #[cfg(test)]
    static OPTED_IN: Cell<bool> = const { Cell::new(false) };
}

#[inline]
pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub(crate) fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// One traced call, shared with the threads it enters.
pub(crate) struct Trace {
    request_id: Option<u32>,
    api: &'static Location<'static>,
    seq: u64,
    started: Instant,
    started_unix_us: u64,
    plan_us: AtomicU64,
    first_emit_us: AtomicU64,
    stage_us: [AtomicU64; STAGES.len()],
    stage_calls: [AtomicU32; STAGES.len()],
    hits: [AtomicU32; CACHES.len()],
    misses: [AtomicU32; CACHES.len()],
    failed: AtomicBool,
}

impl Trace {
    /// A trace for a call of `request_id`, when tracing is on.
    #[inline]
    #[track_caller]
    pub(crate) fn begin(request_id: Option<u32>) -> Option<Arc<Trace>> {
        if !enabled() {
            return None;
        }
        Self::start(request_id, Location::caller())
    }

    #[cold]
    fn start(request_id: Option<u32>, api: &'static Location<'static>) -> Option<Arc<Trace>> {
        #[cfg(test)]
        if !OPTED_IN.with(Cell::get) {
            return None;
        }
        let started_unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_micros() as u64);
        Some(Arc::new(Trace {
            request_id,
            api,
            seq: SEQ.fetch_add(1, Ordering::Relaxed),
            started: Instant::now(),
            started_unix_us,
            plan_us: AtomicU64::new(UNSET),
            first_emit_us: AtomicU64::new(UNSET),
            stage_us: Default::default(),
            stage_calls: Default::default(),
            hits: Default::default(),
            misses: Default::default(),
            failed: AtomicBool::new(false),
        }))
    }

    fn since_start(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.started).as_micros() as u64
    }

    fn add_stage(&self, stage: Stage, micros: u64) {
        self.stage_us[stage as usize].fetch_add(micros, Ordering::Relaxed);
        self.stage_calls[stage as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_cache(&self, cache: Cache, hit: bool) {
        let counters = if hit { &self.hits } else { &self.misses };
        counters[cache as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn fail(&self) {
        self.failed.store(true, Ordering::Relaxed);
    }

    /// Ends the call and keeps its record; `cancelled_at` is when its cancel came, if traced.
    pub(crate) fn finish(&self, cancelled: bool, cancelled_at: Option<Instant>) {
        if !enabled() {
            return;
        }
        let ended = Instant::now();
        let drain_us = cancelled_at.map(|at| ended.saturating_duration_since(at.max(self.started)));
        let mut stages = Map::new();
        let plan_us = self.plan_us.load(Ordering::Relaxed);
        if plan_us != UNSET {
            stages.insert(
                Stage::Plan.name().into(),
                json!({"us": plan_us, "calls": 1}),
            );
        }
        for stage in STAGES {
            let calls = self.stage_calls[stage as usize].load(Ordering::Relaxed);
            if calls > 0 {
                let us = self.stage_us[stage as usize].load(Ordering::Relaxed);
                stages.insert(stage.name().into(), json!({"us": us, "calls": calls}));
            }
        }
        let mut caches = Map::new();
        for cache in CACHES {
            let hits = self.hits[cache as usize].load(Ordering::Relaxed);
            let misses = self.misses[cache as usize].load(Ordering::Relaxed);
            if hits + misses > 0 {
                caches.insert(cache.name().into(), json!({"hits": hits, "misses": misses}));
            }
        }
        let outcome = if cancelled {
            "cancelled"
        } else if self.failed.load(Ordering::Relaxed) {
            "failed"
        } else {
            "completed"
        };
        let first_emit_us = self.first_emit_us.load(Ordering::Relaxed);
        push(json!({
            "seq": self.seq,
            "request_id": self.request_id,
            "api": format!("{}:{}", self.api.file(), self.api.line()),
            "started_unix_us": self.started_unix_us,
            "total_us": self.since_start(ended),
            "outcome": outcome,
            "cancel_to_end_us": drain_us.map(|drain| drain.as_micros() as u64),
            "first_emit_us": (first_emit_us != UNSET).then_some(first_emit_us),
            "stages": stages,
            "caches": caches,
        }));
    }
}

struct Ring {
    records: VecDeque<Value>,
    dropped: u64,
}

fn push(record: Value) {
    let mut ring = RING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if ring.records.len() == CAPACITY {
        ring.records.pop_front();
        ring.dropped += 1;
    }
    ring.records.push_back(record);
}

/// The finished traces, oldest first, and how many were dropped since the last take.
pub(crate) fn take() -> Value {
    let mut ring = RING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let records: Vec<Value> = ring.records.drain(..).collect();
    let dropped = std::mem::take(&mut ring.dropped);
    ring.records.shrink_to_fit();
    json!({"enabled": enabled(), "capacity": CAPACITY, "dropped": dropped, "traces": records})
}

/// The trace this thread works for, while tracing is on.
#[inline]
pub(crate) fn current() -> Option<Arc<Trace>> {
    if !enabled() {
        return None;
    }
    CURRENT.with(|current| current.borrow().clone())
}

/// Makes `trace` this thread's until the result drops; nothing without one.
#[inline]
pub(crate) fn enter(trace: &Option<Arc<Trace>>) -> Option<Restore> {
    let trace = trace.as_ref()?;
    Some(Restore(
        CURRENT.with(|current| current.replace(Some(Arc::clone(trace)))),
    ))
}

pub(crate) struct Restore(Option<Arc<Trace>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
    }
}

/// Counts a lookup of `cache` for this thread's trace.
#[inline]
pub(crate) fn cache(cache: Cache, hit: bool) {
    if enabled() {
        note_current(cache, hit);
    }
}

#[cold]
fn note_current(cache: Cache, hit: bool) {
    CURRENT.with(|current| {
        if let Some(trace) = current.borrow().as_ref() {
            trace.note_cache(cache, hit);
        }
    });
}

/// Times `stage` for this thread's trace until the result drops.
#[inline]
pub(crate) fn stage(stage: Stage) -> StageTimer {
    if !enabled() {
        return StageTimer(None);
    }
    StageTimer::start(stage)
}

#[must_use]
pub(crate) struct StageTimer(Option<Running>);

struct Running {
    trace: Arc<Trace>,
    stage: Stage,
    started: Instant,
}

impl StageTimer {
    #[cold]
    fn start(stage: Stage) -> Self {
        let bit = 1 << stage as u32;
        if ACTIVE.with(Cell::get) & bit != 0 {
            return Self(None);
        }
        let Some(trace) = CURRENT.with(|current| current.borrow().clone()) else {
            return Self(None);
        };
        ACTIVE.with(|active| active.set(active.get() | bit));
        let started = Instant::now();
        let at = trace.since_start(started);
        let _ = trace
            .plan_us
            .compare_exchange(UNSET, at, Ordering::Relaxed, Ordering::Relaxed);
        if stage == Stage::Emit {
            let _ = trace.first_emit_us.compare_exchange(
                UNSET,
                at,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        Self(Some(Running {
            trace,
            stage,
            started,
        }))
    }
}

impl Drop for StageTimer {
    fn drop(&mut self) {
        if let Some(running) = self.0.take() {
            ACTIVE.with(|active| active.set(active.get() & !(1 << running.stage as u32)));
            let micros = running.started.elapsed().as_micros() as u64;
            running.trace.add_stage(running.stage, micros);
        }
    }
}

/// When a semantic search's token was cancelled, kept only while tracing is on.
#[derive(Default)]
pub(crate) struct CancelMark(OnceLock<Instant>);

impl CancelMark {
    #[inline]
    pub(crate) fn mark(&self) {
        if enabled() {
            let _ = self.0.set(Instant::now());
        }
    }
}

/// A semantic search's trace: its own timings, recorded when it drops.
pub(crate) struct SemanticTrace<'a> {
    trace: Arc<Trace>,
    mark: &'a CancelMark,
    cancel: &'a crate::search_cancellation::SearchCancellation,
    completed: bool,
}

impl<'a> SemanticTrace<'a> {
    #[inline]
    #[track_caller]
    pub(crate) fn begin(
        mark: &'a CancelMark,
        cancel: &'a crate::search_cancellation::SearchCancellation,
    ) -> Option<Self> {
        Some(Self {
            trace: Trace::begin(None)?,
            mark,
            cancel,
            completed: false,
        })
    }

    /// The search returned a page measured as `timings` (none: no semantic backend).
    pub(crate) fn completed(
        &mut self,
        timings: Option<&crate::api::search_engine::SemanticTimings>,
    ) {
        self.completed = true;
        let Some(timings) = timings else {
            return;
        };
        let micros = |ms: f64| (ms * 1000.0).round().max(0.0) as u64;
        for (stage, ms) in [
            (Stage::SemanticLexical, Some(timings.lexical_ms)),
            (Stage::Semantic, Some(timings.semantic_ms)),
            (Stage::Embed, timings.embed_ms),
            (Stage::Scan, timings.scan_ms),
            (Stage::Resolve, timings.resolve_ms),
            (Stage::Fuse, Some(timings.fuse_ms)),
            (Stage::SemanticHydrate, Some(timings.hydrate_ms)),
            (Stage::Page, Some(timings.page_ms)),
        ] {
            if let Some(ms) = ms {
                self.trace.add_stage(stage, micros(ms));
            }
        }
    }
}

impl Drop for SemanticTrace<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.trace.fail();
        }
        let cancelled = !self.completed && self.cancel.is_cancelled();
        self.trace.finish(cancelled, self.mark.0.get().copied());
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    static LOCK: Mutex<()> = Mutex::new(());

    /// Runs `run` with tracing `on` for requests this thread begins; other tests' requests
    /// stay untraced. Serialized, and the ring starts empty.
    pub(crate) fn with_tracing<T>(on: bool, run: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                set_enabled(false);
                OPTED_IN.with(|opted| opted.set(false));
            }
        }
        let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _reset = Reset;
        take();
        OPTED_IN.with(|opted| opted.set(true));
        set_enabled(on);
        run()
    }

    /// Traces requests this thread begins too, during a `with_tracing` run.
    #[cfg_attr(
        not(all(feature = "semantic-mock", not(feature = "semantic-onnx"))),
        allow(dead_code)
    )]
    pub(crate) fn opt_in_this_thread() {
        OPTED_IN.with(|opted| opted.set(true));
    }

    pub(crate) fn traces() -> Vec<Value> {
        match take()["traces"].take() {
            Value::Array(traces) => traces,
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{traces, with_tracing};
    use super::*;

    #[test]
    fn tracing_off_records_and_allocates_nothing() {
        with_tracing(false, || {
            let ((), bytes) = crate::allocation_counter::allocated(|| {
                let trace = Trace::begin(Some(1));
                assert!(trace.is_none());
                let _entered = enter(&trace);
                let _timer = stage(Stage::Collect);
                cache(Cache::Page, true);
                assert!(current().is_none());
                CancelMark::default().mark();
            });
            assert_eq!(bytes, 0);
            assert!(traces().is_empty());
        });
    }

    #[test]
    fn stages_nest_once_and_record_plan_and_first_emit() {
        with_tracing(true, || {
            let trace = Trace::begin(Some(5));
            {
                let _entered = enter(&trace);
                let _collect = stage(Stage::Collect);
                let _nested = stage(Stage::Collect);
                cache(Cache::Page, false);
                cache(Cache::Page, true);
                drop(stage(Stage::Emit));
            }
            cache(Cache::Page, true);
            trace.unwrap().finish(false, None);
            let traces = traces();
            assert_eq!(traces.len(), 1);
            let record = &traces[0];
            assert_eq!(record["request_id"], 5);
            assert_eq!(record["outcome"], "completed");
            assert_eq!(record["stages"]["collect"]["calls"], 1);
            assert_eq!(record["stages"]["emit"]["calls"], 1);
            assert!(record["stages"]["plan"]["us"].is_u64());
            assert!(record["first_emit_us"].is_u64());
            assert_eq!(record["caches"]["page"], json!({"hits": 1, "misses": 1}));
            assert!(record["cancel_to_end_us"].is_null());
            assert!(record["api"].as_str().unwrap().contains("request_trace.rs"));
        });
    }

    #[test]
    fn the_ring_keeps_only_the_latest_records() {
        with_tracing(true, || {
            for id in 0..CAPACITY as u32 + 10 {
                Trace::begin(Some(id)).unwrap().finish(false, None);
            }
            let taken = take();
            assert_eq!(taken["dropped"], 10);
            let traces = taken["traces"].as_array().unwrap();
            assert_eq!(traces.len(), CAPACITY);
            assert_eq!(traces[0]["request_id"], 10);
            assert!(take()["traces"].as_array().unwrap().is_empty());
        });
    }

    #[test]
    fn a_trace_finished_while_off_is_not_kept() {
        with_tracing(true, || {
            let trace = Trace::begin(None).unwrap();
            set_enabled(false);
            trace.finish(false, None);
            assert!(traces().is_empty());
        });
    }
}
