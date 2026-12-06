//! Cancelling a lexical search by the request id its caller gave it.
//!
//! The application searches as the user types, so a search is often obsolete before
//! it ends, and a heavy one holds a core while the next search waits. A caller tags
//! the calls of one search (its stream, count and per-book count) with one request
//! id, and [`LexicalCancellations::cancel`] stops all of them. A search looks at its
//! flag before it runs, at each segment, every [`CHECK_EVERY`] documents within one,
//! and before it returns or streams anything. A cancelled count fails with
//! [`LexicalSearchCancelled`]; a cancelled stream ends without another event.
//!
//! A cancel that arrives before the call it cancels is remembered, so the call stops
//! at once when it starts; [`REMEMBERED`] such ids are kept.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TantivyError, TERMINATED};

use crate::request_trace::Trace;
use crate::search_cancellation::SearchCancellation;

/// Documents a scorer passes between two looks at its flag.
const CHECK_EVERY: u32 = 4_096;
/// Cancelled ids with no call running that are still remembered.
const REMEMBERED: usize = 1_024;

/// The error of a cancelled lexical search. Its message is
/// [`LexicalSearchCancelled::MESSAGE`], which the application matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LexicalSearchCancelled;

impl LexicalSearchCancelled {
    pub const MESSAGE: &'static str = "lexical search cancelled";

    #[cfg(any(feature = "flutter-bridge", test))]
    pub(crate) fn is(err: &anyhow::Error) -> bool {
        err.downcast_ref::<Self>().is_some()
    }
}

impl fmt::Display for LexicalSearchCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::MESSAGE)
    }
}

impl std::error::Error for LexicalSearchCancelled {}

#[derive(Default)]
struct Entry {
    flag: Arc<AtomicBool>,
    running: usize,
    /// When the first cancel came, while tracing was on.
    cancelled_at: Option<Instant>,
}

#[derive(Default)]
struct Registry {
    entries: HashMap<u32, Entry>,
    /// Cancelled ids with no call running, oldest first.
    remembered: VecDeque<u32>,
}

impl Registry {
    fn remember(&mut self, id: u32) {
        self.remembered.push_back(id);
        while self.remembered.len() > REMEMBERED {
            if let Some(old) = self.remembered.pop_front() {
                if self.entries.get(&old).is_some_and(|e| e.running == 0) {
                    self.entries.remove(&old);
                }
            }
        }
    }
}

/// The request ids of running lexical searches.
#[derive(Default)]
pub(crate) struct LexicalCancellations(Mutex<Registry>);

impl LexicalCancellations {
    /// Starts one call of request `id`; no id, no cancellation.
    #[track_caller]
    pub(crate) fn begin(&self, id: Option<u32>) -> LexicalRequest<'_> {
        let trace = Trace::begin(id);
        let Some(id) = id else {
            return LexicalRequest {
                flag: None,
                registry: self,
                id: None,
                trace,
            };
        };
        let mut registry = self.0.lock().unwrap();
        let entry = registry.entries.entry(id).or_default();
        entry.running += 1;
        LexicalRequest {
            flag: Some(Arc::clone(&entry.flag)),
            registry: self,
            id: Some(id),
            trace,
        }
    }

    /// Stops every call of request `id`, running or still to come.
    pub(crate) fn cancel(&self, id: u32) {
        let mut registry = self.0.lock().unwrap();
        let entry = registry.entries.entry(id).or_default();
        let first = !entry.flag.swap(true, Ordering::Relaxed);
        if first && crate::request_trace::enabled() {
            entry.cancelled_at = Some(Instant::now());
        }
        if first && entry.running == 0 {
            registry.remember(id);
        }
    }

    /// Ends one call of `id`, and says when its cancel came, if traced.
    fn end(&self, id: u32) -> Option<Instant> {
        let mut registry = self.0.lock().unwrap();
        let entry = registry.entries.get_mut(&id)?;
        entry.running -= 1;
        let cancelled_at = entry.cancelled_at;
        if entry.running > 0 {
            return cancelled_at;
        }
        if entry.flag.load(Ordering::Relaxed) {
            registry.remember(id);
        } else {
            registry.entries.remove(&id);
        }
        cancelled_at
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.lock().unwrap().entries.len()
    }
}

/// One call of a request; ends it when dropped.
pub(crate) struct LexicalRequest<'a> {
    flag: Option<Arc<AtomicBool>>,
    registry: &'a LexicalCancellations,
    id: Option<u32>,
    trace: Option<Arc<Trace>>,
}

/// What a scan watches: a request id's flag, or a semantic search's token.
#[derive(Clone)]
enum Signal {
    Flag(Arc<AtomicBool>),
    Semantic(SearchCancellation),
}

impl Signal {
    #[inline]
    fn is_set(&self) -> bool {
        match self {
            Signal::Flag(flag) => flag.load(Ordering::Relaxed),
            Signal::Semantic(token) => token.is_cancelled(),
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Signal>> = const { RefCell::new(None) };
}

/// Cancellation shared with parallel hydration workers, with the request's trace.
#[derive(Clone, Default)]
pub(crate) struct LexicalFlag(Option<Signal>, Option<Arc<Trace>>);

impl LexicalFlag {
    pub(crate) fn shared(flag: &Arc<AtomicBool>) -> Self {
        Self(Some(Signal::Flag(Arc::clone(flag))), None)
    }

    /// A semantic search's token, so that its lexical work stops with it.
    pub(crate) fn from_semantic(token: &SearchCancellation) -> Self {
        Self(Some(Signal::Semantic(token.clone())), None)
    }

    pub(crate) fn current() -> Self {
        Self(
            CURRENT.with(|current| current.borrow().clone()),
            crate::request_trace::current(),
        )
    }

    /// Makes this the current thread's cancellation until the guard drops.
    pub(crate) fn enter(&self) -> impl Drop {
        RestoreScope(
            CURRENT.with(|current| current.replace(self.0.clone())),
            crate::request_trace::enter(&self.1),
        )
    }

    /// Counts a cache lookup for the request's trace, on whichever thread it runs.
    #[inline]
    pub(crate) fn note_cache(&self, cache: crate::request_trace::Cache, hit: bool) {
        if let Some(trace) = &self.1 {
            trace.note_cache(cache, hit);
        }
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0.as_ref().is_some_and(Signal::is_set)
    }

    pub(crate) fn check(&self) -> anyhow::Result<()> {
        if self.is_set() {
            return Err(LexicalSearchCancelled.into());
        }
        Ok(())
    }

    pub(crate) fn check_tantivy(&self) -> tantivy::Result<()> {
        match &self.0 {
            Some(signal) => cancelled(signal),
            None => Ok(()),
        }
    }

    pub(crate) fn wrap(&self, query: Box<dyn Query>) -> Box<dyn Query> {
        match &self.0 {
            Some(signal) => Box::new(CancellableQuery {
                inner: query,
                signal: signal.clone(),
            }),
            None => query,
        }
    }
}

pub(crate) fn check_current() -> anyhow::Result<()> {
    LexicalFlag::current().check()
}

struct RestoreScope(Option<Signal>, Option<crate::request_trace::Restore>);

impl Drop for RestoreScope {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
        drop(self.1.take());
    }
}

impl LexicalRequest<'_> {
    pub(crate) fn enter(&self) -> impl Drop {
        RestoreScope(
            CURRENT.with(|current| current.replace(self.signal())),
            crate::request_trace::enter(&self.trace),
        )
    }

    /// Carries cancellation through query preparation and restores nested callers.
    pub(crate) fn scope<T>(&self, run: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.check()?;
        let _restore = self.enter();
        self.finish(run())
    }

    fn signal(&self) -> Option<Signal> {
        self.flag.clone().map(Signal::Flag)
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub(crate) fn check(&self) -> anyhow::Result<()> {
        if self.is_cancelled() {
            return Err(LexicalSearchCancelled.into());
        }
        Ok(())
    }

    /// `result`, unless the request was cancelled while it ran: a cancelled scan
    /// may have stopped early, so its result is never handed out.
    pub(crate) fn finish<T>(&self, result: anyhow::Result<T>) -> anyhow::Result<T> {
        if let (Some(trace), Err(_)) = (&self.trace, &result) {
            trace.fail();
        }
        self.check()?;
        result
    }

    /// `query`, stopping its segment scans once the request is cancelled.
    pub(crate) fn wrap(&self, query: Box<dyn Query>) -> Box<dyn Query> {
        match self.signal() {
            Some(signal) => Box::new(CancellableQuery {
                inner: query,
                signal,
            }),
            None => query,
        }
    }
}

impl Drop for LexicalRequest<'_> {
    fn drop(&mut self) {
        let cancelled_at = self.id.and_then(|id| self.registry.end(id));
        if let Some(trace) = self.trace.take() {
            trace.finish(self.is_cancelled(), cancelled_at);
        }
    }
}

fn cancelled(signal: &Signal) -> tantivy::Result<()> {
    if signal.is_set() {
        return Err(TantivyError::InternalError(
            LexicalSearchCancelled::MESSAGE.to_string(),
        ));
    }
    Ok(())
}

/// `inner`, whose scans stop and fail once `signal` is raised. Its `Debug` is the
/// inner query's: the page cache keys on it, and a cancelled scan stores nothing.
struct CancellableQuery {
    inner: Box<dyn Query>,
    signal: Signal,
}

impl Clone for CancellableQuery {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.box_clone(),
            signal: self.signal.clone(),
        }
    }
}

impl fmt::Debug for CancellableQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.inner, f)
    }
}

impl Query for CancellableQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        cancelled(&self.signal)?;
        Ok(Box::new(CancellableWeight {
            inner: self.inner.weight(enable_scoring)?,
            signal: self.signal.clone(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a tantivy::Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct CancellableWeight {
    inner: Box<dyn Weight>,
    signal: Signal,
}

impl Weight for CancellableWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        cancelled(&self.signal)?;
        Ok(Box::new(CancellableScorer {
            inner: self.inner.scorer(reader, boost)?,
            signal: self.signal.clone(),
            until_check: CHECK_EVERY,
            stopped: false,
        }))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        cancelled(&self.signal)?;
        let count = self.inner.count(reader)?;
        cancelled(&self.signal)?;
        Ok(count)
    }

    fn for_each(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        let mut scorer = self.scorer(reader, 1.0)?;
        let mut doc = scorer.doc();
        while doc != TERMINATED {
            callback(doc, scorer.score());
            doc = scorer.advance();
        }
        cancelled(&self.signal)
    }

    fn for_each_no_score(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        let mut scorer = self.scorer(reader, 1.0)?;
        let mut buffer = [0; tantivy::COLLECT_BLOCK_BUFFER_LEN];
        loop {
            let filled = scorer.fill_buffer(&mut buffer);
            callback(&buffer[..filled]);
            if filled != buffer.len() {
                break;
            }
        }
        cancelled(&self.signal)
    }

    // Delegated so the inner weight keeps its block-max pruning; once cancelled,
    // an unbeatable threshold makes it skip what is left.
    fn for_each_pruning(
        &self,
        threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        cancelled(&self.signal)?;
        self.inner
            .for_each_pruning(threshold, reader, &mut |doc, score| {
                if self.signal.is_set() {
                    return Score::MAX;
                }
                callback(doc, score)
            })?;
        cancelled(&self.signal)
    }
}

struct CancellableScorer {
    inner: Box<dyn Scorer>,
    signal: Signal,
    until_check: u32,
    stopped: bool,
}

impl CancellableScorer {
    fn stop_if_cancelled(&mut self) -> bool {
        if !self.stopped && self.signal.is_set() {
            self.stopped = true;
        }
        self.stopped
    }
}

impl DocSet for CancellableScorer {
    fn advance(&mut self) -> DocId {
        self.until_check -= 1;
        if self.until_check == 0 {
            self.until_check = CHECK_EVERY;
            if self.stop_if_cancelled() {
                return TERMINATED;
            }
        }
        if self.stopped {
            return TERMINATED;
        }
        self.inner.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.stop_if_cancelled() {
            return TERMINATED;
        }
        self.inner.seek(target)
    }

    fn fill_buffer(&mut self, buffer: &mut [DocId; tantivy::COLLECT_BLOCK_BUFFER_LEN]) -> usize {
        if self.stop_if_cancelled() {
            return 0;
        }
        self.inner.fill_buffer(buffer)
    }

    fn doc(&self) -> DocId {
        if self.stopped {
            return TERMINATED;
        }
        self.inner.doc()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for CancellableScorer {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::collector::{Count, TopDocs};
    use tantivy::query::AllQuery;
    use tantivy::schema::{Schema, STRING};
    use tantivy::{doc, Index};

    fn index(docs: usize) -> Index {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("text", STRING);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 50_000_000).unwrap();
        for n in 0..docs {
            writer.add_document(doc!(field => format!("w{n}"))).unwrap();
        }
        writer.commit().unwrap();
        index
    }

    #[test]
    fn an_uncancelled_request_counts_as_the_bare_query() {
        let index = index(10_000);
        let searcher = index.reader().unwrap().searcher();
        let calls = LexicalCancellations::default();
        let request = calls.begin(Some(7));
        let query = request.wrap(Box::new(AllQuery));
        assert_eq!(searcher.search(query.as_ref(), &Count).unwrap(), 10_000);
        let top = TopDocs::with_limit(3).order_by_score();
        assert_eq!(searcher.search(query.as_ref(), &top).unwrap().len(), 3);
        assert_eq!(format!("{query:?}"), format!("{:?}", AllQuery));
        assert!(request.finish(Ok(())).is_ok());
        drop(request);
        assert_eq!(calls.len(), 0);
    }

    #[test]
    fn a_cancel_mid_scan_stops_it_and_fails_the_search() {
        let index = index(20_000);
        let searcher = index.reader().unwrap().searcher();
        let calls = LexicalCancellations::default();
        let request = calls.begin(Some(1));
        let query = request.wrap(Box::new(AllQuery));
        let weight = query
            .weight(EnableScoring::disabled_from_searcher(&searcher))
            .unwrap();
        let mut seen = 0;
        let result = weight.for_each_no_score(searcher.segment_reader(0), &mut |docs| {
            seen += docs.len();
            if seen >= 1_000 {
                calls.cancel(1);
            }
        });
        assert!(result.is_err());
        assert!(seen < 20_000);
        let err = request.finish(Ok(5)).unwrap_err();
        assert!(LexicalSearchCancelled::is(&err));
        assert_eq!(err.to_string(), LexicalSearchCancelled::MESSAGE);
        assert!(searcher.search(query.as_ref(), &Count).is_err());
    }

    #[test]
    fn a_cancel_before_the_call_is_remembered_and_other_ids_run() {
        let calls = LexicalCancellations::default();
        calls.cancel(3);
        assert!(calls.begin(Some(3)).check().is_err());
        assert!(calls.begin(Some(4)).check().is_ok());
        assert!(calls.begin(None).check().is_ok());
        for id in 100..100 + REMEMBERED as u32 {
            calls.cancel(id);
        }
        assert_eq!(calls.len(), REMEMBERED);
        assert!(calls.begin(Some(3)).check().is_ok());
    }
    #[test]
    fn nested_scopes_restore_the_parent_and_parallel_workers_keep_the_flag() {
        let calls = LexicalCancellations::default();
        let parent = calls.begin(Some(1));
        parent
            .scope(|| {
                let flag = LexicalFlag::current();
                calls.cancel(1);
                assert!(flag.check().is_err());
                let child = calls.begin(Some(2));
                child.scope(|| {
                    check_current()?;
                    Ok(())
                })?;
                assert!(check_current().is_err());
                std::thread::scope(|scope| {
                    assert!(scope.spawn(|| flag.check()).join().unwrap().is_err())
                });
                Ok(())
            })
            .unwrap_err();
        assert!(check_current().is_ok());
    }

    #[test]
    fn a_semantic_token_cancels_the_scans_of_the_scope_it_entered() {
        let index = index(20_000);
        let searcher = index.reader().unwrap().searcher();
        let token = SearchCancellation::default();
        let flag = LexicalFlag::from_semantic(&token);
        let query = {
            let _entered = flag.enter();
            assert!(check_current().is_ok());
            LexicalFlag::current().wrap(Box::new(AllQuery))
        };
        assert_eq!(searcher.search(query.as_ref(), &Count).unwrap(), 20_000);
        token.cancel();
        assert!(flag.is_set() && flag.check().is_err());
        assert!(searcher.search(query.as_ref(), &Count).is_err());
        assert!(check_current().is_ok(), "the scope was left");
    }
}
