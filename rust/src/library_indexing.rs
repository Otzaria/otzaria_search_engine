//! [`SearchEngine::add_library_books`]: books read from their database and prepared on
//! several threads at once, enqueued in input order on the calling thread.
//!
//! Source text and prepared documents spill to temporary files before growing beyond
//! their per-book buffers. A bounded reservation is taken before any book is read.
//!
//! [`SearchEngine::add_library_books`]: crate::api::search_engine::SearchEngine::add_library_books

use crate::api::library_indexing::{
    IndexingCancellationToken, LibraryBookInput, LibraryBookResult, LibraryBookSource,
    LibraryBookStatus,
};
use crate::api::search_engine::{
    line_source_book, PreparedTextBook, SearchEngine, TextBookMeta, TextStorage,
};
use crate::indexing_buffers::PreparationPolicy;
#[cfg(test)]
use crate::line_source::IndexingText;
use crate::line_source::{self, Source, SourceUnavailable};
use crate::memory_budget::SystemMemory;
use anyhow::Result;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tantivy::IndexWriter;

/// The book whose preparation panics, for tests.
#[cfg(test)]
pub(crate) static PANIC_ON_BOOK: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(i64::MIN);

/// The book whose preparation panics after its transient copies were charged, for tests.
#[cfg(test)]
pub(crate) static PANIC_AFTER_READ: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(i64::MIN);

/// Off: every book of a batch opens its own scan connection, as before pooling.
#[cfg(test)]
pub(crate) static RETAIN_CONNECTIONS: AtomicBool = AtomicBool::new(true);

type MemorySampler = Arc<dyn Fn() -> Option<SystemMemory> + Send + Sync>;

#[cfg(test)]
thread_local! {
    /// Replaces the memory samples of batches started on this thread.
    pub(crate) static MEMORY_SAMPLER: std::cell::RefCell<Option<MemorySampler>> =
        const { std::cell::RefCell::new(None) };
}

/// The line source of a book's `source` and `attached_slug`, or why they do not name one.
pub(crate) fn line_source_of(
    source: LibraryBookSource,
    attached_slug: Option<&str>,
) -> std::result::Result<Source, String> {
    match (source, attached_slug) {
        (LibraryBookSource::Library, None) => Ok(Source::Library),
        (LibraryBookSource::UserBooks, None) => Ok(Source::UserBooks),
        (LibraryBookSource::Attached, Some(slug)) => {
            Source::attached(slug).ok_or_else(|| format!("invalid attached database slug {slug:?}"))
        }
        (source, slug) => Err(format!(
            "attached_slug must be given exactly for LibraryBookSource::Attached, got \
             {source:?} with {slug:?}"
        )),
    }
}

/// A book's text as the app would hand it to `add_text_book_bytes`. A read that fails is
/// logged by the line source and comes back `SourceUnavailable::Failed`.
#[cfg(test)]
pub(crate) fn read_library_book(
    source: Source,
    book_id: i64,
    db_title: Option<&str>,
) -> std::result::Result<Option<IndexingText>, SourceUnavailable> {
    // The app puts `line_note` bodies back only in books of the library (`_dbBookNotes`).
    let with_notes = source == Source::Library;
    let session = line_source::begin_scan(source)?;
    let started = Instant::now();
    let result = session.read(|store| {
        store.read_book_for_indexing_buffered(
            book_id,
            db_title,
            with_notes,
            &|| !session.is_current(),
            None,
            1 << 20,
            false,
        )
    });
    crate::indexing_diagnostics::source_read(started.elapsed());
    result
}

pub(crate) fn library_book_fingerprint(
    source: Source,
    book_id: i64,
    db_title: Option<&str>,
) -> Result<Option<u64>> {
    let session = line_source::begin_scan(source).map_err(|unavailable| {
        anyhow::anyhow!("book {book_id} of {source:?} cannot be read: {unavailable:?}")
    })?;
    let text = session
        .read(|store| {
            store.read_book_for_indexing_buffered(
                book_id,
                db_title,
                source == Source::Library,
                &|| !session.is_current(),
                None,
                0,
                true,
            )
        })
        .map_err(|unavailable| {
            anyhow::anyhow!("book {book_id} of {source:?} cannot be read: {unavailable:?}")
        })?;
    text.filter(|text| !text.text.is_empty())
        .map(|text| text.text.fingerprint())
        .transpose()
}

pub(crate) enum Outcome {
    Prepared(Box<PreparedTextBook>),
    Done(LibraryBookResult),
}

fn result(book: &LibraryBookInput, status: LibraryBookStatus) -> LibraryBookResult {
    LibraryBookResult {
        book_id: book.book_id,
        status,
        docs: 0,
        text_storage: book.text_storage,
        book_number: 0,
        content_hash: 0,
        text_hash: 0,
        metadata_hash: 0,
        source_hash: 0,
        error: None,
    }
}

fn failed(book: &LibraryBookInput, error: impl std::fmt::Display) -> LibraryBookResult {
    LibraryBookResult {
        error: Some(error.to_string()),
        ..result(book, LibraryBookStatus::Failed)
    }
}

/// Reads and prepares one book; never touches the writer.
#[cfg(test)]
pub(crate) fn prepare(engine: &SearchEngine, book: &LibraryBookInput) -> Outcome {
    prepare_checked(
        engine,
        book,
        engine.library_preparation_policy(),
        &|| false,
        None,
    )
}

/// [`prepare`] as the first book of a batch of `policy` whose memory samples read
/// `available`, with the policy it was prepared with and its transient charge.
#[cfg(test)]
pub(crate) fn prepare_with_memory(
    engine: &SearchEngine,
    book: &LibraryBookInput,
    policy: PreparationPolicy,
    available: u64,
) -> (Outcome, PreparationPolicy, usize) {
    let budget = Budget::new(
        policy,
        Arc::new(move || Some(SystemMemory { available })),
        Duration::ZERO,
    );
    let admitted = budget
        .admit(0, &|| false)
        .expect("the first book is admitted");
    let used = Cell::new(admitted);
    let charged = Cell::new(0);
    let outcome = prepare_checked(
        engine,
        book,
        admitted,
        &|| false,
        Some(BookCharge {
            budget: &budget,
            policy: &used,
            extra: &charged,
        }),
    );
    budget.release(admitted.reservation(), charged.get());
    (outcome, used.get(), charged.get())
}

/// Where a batch book records the transient bytes it charged and the policy it used.
struct BookCharge<'a> {
    budget: &'a Budget,
    policy: &'a Cell<PreparationPolicy>,
    extra: &'a Cell<usize>,
}

fn prepare_checked(
    engine: &SearchEngine,
    book: &LibraryBookInput,
    policy: PreparationPolicy,
    stop: &dyn Fn() -> bool,
    charge: Option<BookCharge<'_>>,
) -> Outcome {
    #[cfg(test)]
    if book.book_id == PANIC_ON_BOOK.load(Ordering::Relaxed) {
        panic!("preparing book {} panics", book.book_id);
    }
    let source = match line_source_of(book.source, book.attached_slug.as_deref()) {
        Ok(source) => source,
        Err(error) => return Outcome::Done(failed(book, error)),
    };
    if book.text_storage == TextStorage::LibraryDb
        && line_source_book(&book.file_path) != Some((source, book.book_id))
    {
        return Outcome::Done(failed(
            book,
            format!(
                "TextStorage::LibraryDb needs the file_path of book {} in {source:?}, got {:?}",
                book.book_id, book.file_path
            ),
        ));
    }
    let session = match line_source::begin_scan(source) {
        Ok(session) => session,
        Err(unavailable) => {
            return Outcome::Done(LibraryBookResult {
                error: Some(format!("{unavailable:?}")),
                ..result(book, LibraryBookStatus::Unavailable)
            })
        }
    };
    let generation = session.generation();
    let read_started = Instant::now();
    let read = session.read(|store| {
        store.read_book_for_indexing_buffered(
            book.book_id,
            book.db_title.as_deref(),
            source == Source::Library,
            &|| stop() || !session.is_current(),
            Some(engine.preparation_directory()),
            policy.text_bytes,
            false,
        )
    });
    crate::indexing_diagnostics::source_read(read_started.elapsed());
    drop(session);
    if stop() {
        return Outcome::Done(result(book, LibraryBookStatus::Cancelled));
    }
    let mut text = match read {
        Err(SourceUnavailable::Failed) => {
            return Outcome::Done(failed(
                book,
                "the book's rows could not be read (see the log)",
            ))
        }
        Err(unavailable) => {
            return Outcome::Done(LibraryBookResult {
                error: Some(format!("{unavailable:?}")),
                ..result(book, LibraryBookStatus::Unavailable)
            })
        }
        Ok(Some(text)) if !text.text.is_empty() => text,
        Ok(_) => return Outcome::Done(result(book, LibraryBookStatus::Missing)),
    };
    let policy = match charge {
        Some(charge) => {
            let full = text
                .text
                .memory_bytes()
                .is_some_and(|source| policy.full_book(source));
            let len = usize::try_from(text.text.len()).unwrap_or(usize::MAX);
            let (policy, extra) = charge.budget.grow(policy, full, len, text.max_row_bytes);
            charge.extra.set(extra);
            charge.policy.set(policy);
            policy
        }
        None => policy,
    };
    #[cfg(test)]
    if book.book_id == PANIC_AFTER_READ.load(Ordering::Relaxed) {
        panic!("preparing book {} panics after its read", book.book_id);
    }
    // As the app: a row holding `\n` would shift every later line off its row, and a book
    // whose `line_note` bodies were put back is no longer its rows.
    let text_storage = if text.row_has_newline || text.has_notes {
        TextStorage::InIndex
    } else {
        book.text_storage
    };
    let meta = TextBookMeta {
        title: book.title.clone(),
        topics: book.topics.clone(),
        file_path: book.file_path.clone(),
        extra_facets: book.extra_facets.clone().unwrap_or_default(),
        source_hash: book.source_hash.unwrap_or(0),
    };
    match engine.prepare_text_book_buffer(
        &meta,
        &mut text.text,
        text_storage,
        &mut text.data_uri_rows,
        policy,
        stop,
    ) {
        Ok(mut prepared) => {
            prepared.source_generation = Some((source, generation));
            Outcome::Prepared(Box::new(prepared))
        }
        Err(_) if stop() => Outcome::Done(result(book, LibraryBookStatus::Cancelled)),
        Err(error) => Outcome::Done(failed(book, format!("{error:#}"))),
    }
}

/// Memory is sampled again at most this often while books wait for admission.
const RESAMPLE_EVERY: Duration = Duration::from_millis(250);

/// Reservations for source/document buffers and the transient copies of read books, and
/// the next input allowed to start.
struct Budget {
    state: Mutex<BudgetState>,
    changed: Condvar,
    policy: PreparationPolicy,
    /// What the batch's workers reserve together.
    limit: usize,
    sample: MemorySampler,
    resample_every: Duration,
}

struct BudgetState {
    /// Admission reservations.
    reserved: usize,
    /// Reservations plus transient charges.
    in_flight: usize,
    next: usize,
    /// What preparation may take of the available memory; `None` when unknown.
    room: Option<usize>,
    sampled: Instant,
}

impl Budget {
    fn new(policy: PreparationPolicy, sample: MemorySampler, resample_every: Duration) -> Self {
        let room = crate::memory_budget::preparation_room(sample());
        crate::indexing_diagnostics::preparation_room(room);
        Self {
            state: Mutex::new(BudgetState {
                reserved: 0,
                in_flight: 0,
                next: 0,
                room,
                sampled: Instant::now(),
            }),
            changed: Condvar::new(),
            policy,
            limit: policy.reservation() * policy.book_workers,
            sample,
            resample_every,
        }
    }

    /// Whether `bytes` more in flight fit the room. Unknown memory gates nothing beyond
    /// the reservations, as before transient charges.
    fn fits(state: &BudgetState, bytes: usize) -> bool {
        state
            .room
            .is_none_or(|room| state.in_flight.saturating_add(bytes) <= room)
    }

    /// Pressure applies at once; relief only past a quarter more, so admission does not flap.
    fn resample(&self, state: &mut BudgetState) {
        if state.sampled.elapsed() < self.resample_every {
            return;
        }
        state.sampled = Instant::now();
        state.room = match (
            state.room,
            crate::memory_budget::preparation_room((self.sample)()),
        ) {
            (Some(old), Some(new)) if new > old && new - old <= old / 4 => Some(old),
            (old, None) => old,
            (_, new) => new,
        };
        crate::indexing_diagnostics::preparation_room(state.room);
    }

    /// Reserves in input order, before reading; later books cannot starve the next one.
    /// Below one normal reservation of room the book streams; nothing in flight always admits.
    fn admit(&self, index: usize, stop: &dyn Fn() -> bool) -> Option<PreparationPolicy> {
        let mut state = self.state.lock().unwrap();
        loop {
            if stop() {
                return None;
            }
            if index == state.next {
                self.resample(&mut state);
                let cap = state.room.map_or(self.limit, |room| room.min(self.limit));
                let policy = if cap < self.policy.reservation() {
                    PreparationPolicy::new(true, 1)
                } else {
                    self.policy
                };
                let bytes = policy.reservation();
                if state.in_flight == 0
                    || (state.reserved.saturating_add(bytes) <= cap && Self::fits(&state, bytes))
                {
                    if policy != self.policy {
                        crate::indexing_diagnostics::pressure_book();
                    }
                    state.reserved += bytes;
                    state.in_flight += bytes;
                    state.next += 1;
                    crate::indexing_diagnostics::reserve(bytes);
                    self.changed.notify_all();
                    return Some(policy);
                }
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap()
                .0;
        }
    }

    /// Charges an admitted book's transient copies after its read, without waiting: a
    /// whole book whose copies do not fit streams instead, with the same documents.
    fn grow(
        &self,
        mut policy: PreparationPolicy,
        full: bool,
        text_len: usize,
        max_line: usize,
    ) -> (PreparationPolicy, usize) {
        let mut state = self.state.lock().unwrap();
        let mut extra = policy.transient_bytes(text_len, max_line, full);
        if full && !Self::fits(&state, extra) {
            policy.allow_full_book = false;
            extra = policy.transient_bytes(text_len, max_line, false);
            crate::indexing_diagnostics::streamed_book();
        }
        state.in_flight += extra;
        crate::indexing_diagnostics::reserve(extra);
        (policy, extra)
    }

    fn release(&self, reserved: usize, extra: usize) {
        let mut state = self.state.lock().unwrap();
        state.reserved -= reserved;
        state.in_flight -= reserved + extra;
        crate::indexing_diagnostics::release(reserved + extra);
        self.changed.notify_all();
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        crate::indexing_diagnostics::release(self.state.get_mut().unwrap().in_flight);
    }
}

fn retain_connections() -> bool {
    #[cfg(test)]
    let retain = RETAIN_CONNECTIONS.load(Ordering::Relaxed);
    #[cfg(not(test))]
    let retain = true;
    retain
}

fn memory_sampler() -> (MemorySampler, Duration) {
    #[cfg(test)]
    if let Some(sampler) = MEMORY_SAMPLER.with(|sampler| sampler.borrow().clone()) {
        return (sampler, Duration::ZERO);
    }
    (
        Arc::new(crate::memory_budget::preparation_memory),
        RESAMPLE_EVERY,
    )
}

/// A book's admission reservation and transient charge, released once it is enqueued.
type Charge = (usize, usize);

/// See [`SearchEngine::add_library_books`].
pub(crate) fn add_library_books(
    engine: &SearchEngine,
    writer: &IndexWriter,
    books: Vec<LibraryBookInput>,
    cancel: Option<&IndexingCancellationToken>,
) -> Result<Vec<LibraryBookResult>> {
    if books.is_empty() {
        return Ok(Vec::new());
    }
    let policy = engine.admit_indexing_preparation()?;
    let started = Instant::now();
    // In input order, before the workers race for them: the same batch numbers its books
    // the same way every time.
    for book in &books {
        engine.book_number(&book.file_path)?;
    }
    let cancelled = || cancel.is_some_and(|token| token.is_cancelled());
    let abort = AtomicBool::new(false);
    let stop = || cancelled() || abort.load(Ordering::Relaxed);
    let next_book = AtomicUsize::new(0);
    let (sample, resample_every) = memory_sampler();
    let budget = Budget::new(policy, sample, resample_every);
    // Small books reuse their sources' connections; the guards close them with the batch.
    let _retained: Vec<_> = books
        .iter()
        .filter_map(|book| line_source_of(book.source, book.attached_slug.as_deref()).ok())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|_| retain_connections())
        .map(|source| line_source::retain_scan_connections(source, policy.book_workers))
        .collect();
    let mut results: Vec<Option<LibraryBookResult>> = vec![None; books.len()];
    let (tx, rx) = mpsc::sync_channel::<(usize, Outcome, Charge)>(policy.book_workers);
    let mut docs_total = 0u64;
    let mut enqueue_time = Duration::ZERO;

    let enqueued = std::thread::scope(|scope| -> Result<()> {
        for _ in 0..policy.book_workers.min(books.len()) {
            let tx = tx.clone();
            let (books, next_book, budget, stop) = (&books, &next_book, &budget, &stop);
            scope.spawn(move || loop {
                let index = next_book.fetch_add(1, Ordering::Relaxed);
                let Some(book) = books.get(index) else {
                    break;
                };
                let Some(admitted) = budget.admit(index, stop) else {
                    break;
                };
                // A panic must still send its outcome and charges so later books can drain.
                let used = Cell::new(admitted);
                let extra = Cell::new(0);
                let outcome = {
                    let _active = crate::indexing_diagnostics::ActivePreparation::start();
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let charge = BookCharge {
                            budget,
                            policy: &used,
                            extra: &extra,
                        };
                        prepare_checked(engine, book, admitted, stop, Some(charge))
                    }))
                    .unwrap_or_else(|_| Outcome::Done(failed(book, "preparing the book panicked")))
                };
                let charge = (admitted.reservation(), extra.get());
                if tx.send((index, outcome, charge)).is_err() {
                    break;
                }
            });
        }
        drop(tx);

        let mut waiting: BTreeMap<usize, (Outcome, Charge)> = BTreeMap::new();
        let mut next = 0usize;
        let enqueue_in_order = |waiting: &mut BTreeMap<usize, (Outcome, Charge)>,
                                next: &mut usize,
                                results: &mut Vec<Option<LibraryBookResult>>,
                                docs_total: &mut u64,
                                enqueue_time: &mut Duration|
         -> Result<()> {
            while let Some((outcome, (reserved, extra))) = waiting.remove(next) {
                let book = &books[*next];
                let done = match outcome {
                    Outcome::Done(done) => done,
                    Outcome::Prepared(_) if cancelled() => {
                        result(book, LibraryBookStatus::Cancelled)
                    }
                    Outcome::Prepared(prepared)
                        if prepared
                            .source_generation
                            .is_some_and(|(source, generation)| {
                                let status = line_source::status(source);
                                status.generation != generation || status.suspend_depth != 0
                            }) =>
                    {
                        result(book, LibraryBookStatus::Unavailable)
                    }
                    Outcome::Prepared(mut prepared) => {
                        let enqueue_started = Instant::now();
                        let docs = prepared.enqueue(writer)?;
                        *enqueue_time += enqueue_started.elapsed();
                        *docs_total += u64::from(docs);
                        LibraryBookResult {
                            book_id: book.book_id,
                            status: LibraryBookStatus::Indexed,
                            docs,
                            text_storage: prepared.text_storage,
                            book_number: prepared.book_number,
                            content_hash: prepared.content_hash,
                            text_hash: prepared.text_hash,
                            metadata_hash: prepared.metadata_hash,
                            source_hash: prepared.source_hash,
                            error: None,
                        }
                    }
                };
                results[*next] = Some(done);
                *next += 1;
                budget.release(reserved, extra);
            }
            Ok(())
        };
        while let Ok((index, outcome, charge)) = rx.recv() {
            waiting.insert(index, (outcome, charge));
            if let Err(error) = enqueue_in_order(
                &mut waiting,
                &mut next,
                &mut results,
                &mut docs_total,
                &mut enqueue_time,
            ) {
                abort.store(true, Ordering::Relaxed);
                budget.changed.notify_all();
                // Release bounded senders before the scope joins them.
                drop(rx);
                return Err(error);
            }
        }
        Ok(())
    });
    enqueued?;

    let results: Vec<LibraryBookResult> = results
        .into_iter()
        .zip(&books)
        .map(|(done, book)| done.unwrap_or_else(|| result(book, LibraryBookStatus::Cancelled)))
        .collect();
    log::info!(
        "add_library_books: {} books, {} indexed, {docs_total} docs in {:?} (enqueue {:?})",
        books.len(),
        results
            .iter()
            .filter(|r| r.status == LibraryBookStatus::Indexed)
            .count(),
        started.elapsed(),
        enqueue_time
    );
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexing_buffers::SQLITE_CONNECTION_BYTES;

    const MIB: usize = 1 << 20;

    #[test]
    fn unknown_memory_keeps_whole_books_and_admission_as_before_transient_charges() {
        let _guard = crate::external_text_tests::guard();
        let policy = PreparationPolicy::new(false, 16);
        let unknown = Budget::new(policy, Arc::new(|| None), Duration::ZERO);
        let full = 3 * 32 * MIB + SQLITE_CONNECTION_BYTES;
        for index in 0..policy.book_workers {
            assert_eq!(unknown.admit(index, &|| false), Some(policy));
        }
        // Every worker busy: a whole book still takes the whole-book path.
        assert_eq!(unknown.grow(policy, true, 32 * MIB, 100), (policy, full));
        // Its charge, still in flight, does not hold back the next admission either.
        unknown.release(policy.reservation(), 0);
        assert!(state(&unknown).1 + policy.reservation() > unknown.limit);
        assert_eq!(unknown.admit(policy.book_workers, &|| false), Some(policy));
        unknown.release(policy.reservation(), full);
        for _ in 1..policy.book_workers {
            unknown.release(policy.reservation(), 0);
        }
        assert_eq!(state(&unknown), (0, 0, None));
    }

    /// A budget whose samples follow `available`, repeating the last one.
    fn budget(policy: PreparationPolicy, available: &[u64]) -> Budget {
        let samples = Mutex::new(available.to_vec());
        Budget::new(
            policy,
            Arc::new(move || {
                let mut samples = samples.lock().unwrap();
                let next = if samples.len() > 1 {
                    samples.remove(0)
                } else {
                    samples[0]
                };
                Some(SystemMemory { available: next })
            }),
            Duration::ZERO,
        )
    }

    fn state(budget: &Budget) -> (usize, usize, Option<usize>) {
        let state = budget.state.lock().unwrap();
        (state.reserved, state.in_flight, state.room)
    }

    #[test]
    fn a_whole_book_whose_copies_do_not_fit_streams_and_every_charge_is_released() {
        // Charges show in the process-wide diagnostics that batch tests check.
        let _guard = crate::external_text_tests::guard();
        let policy = PreparationPolicy::new(false, 16);
        assert_eq!((policy.book_workers, policy.reservation()), (4, 96 * MIB));
        let full = 3 * 32 * MIB + SQLITE_CONNECTION_BYTES;

        let roomy = budget(policy, &[4 << 30]);
        assert_eq!(roomy.admit(0, &|| false), Some(policy));
        assert_eq!(roomy.grow(policy, true, 32 * MIB, 100), (policy, full));
        // Small books stay within the source capacity they did not use.
        assert_eq!(roomy.admit(1, &|| false), Some(policy));
        assert_eq!(roomy.grow(policy, true, MIB, 100), (policy, 0));
        roomy.release(policy.reservation(), full);
        roomy.release(policy.reservation(), 0);
        assert_eq!(state(&roomy).1, 0);

        let tight = budget(policy, &[800 * MIB as u64]);
        assert_eq!(tight.admit(0, &|| false), Some(policy));
        let (streamed, extra) = tight.grow(policy, true, 32 * MIB, 100);
        assert!(!streamed.allow_full_book);
        assert_eq!(extra, policy.transient_bytes(32 * MIB, 100, false));
        assert!(extra < full);
        // The next book waits until the streamed one is enqueued.
        let waited = AtomicUsize::new(0);
        assert_eq!(
            tight.admit(1, &|| waited.fetch_add(1, Ordering::Relaxed) > 2),
            None
        );
        tight.release(policy.reservation(), extra);
        assert_eq!(tight.admit(1, &|| false), Some(policy));
        tight.release(policy.reservation(), 0);
        assert_eq!(state(&tight), (0, 0, Some(200 * MIB)));
    }

    #[test]
    fn falling_memory_streams_later_books_with_hysteresis_and_an_idle_budget_admits() {
        let _guard = crate::external_text_tests::guard();
        let policy = PreparationPolicy::new(false, 16);
        let streaming = PreparationPolicy::new(true, 1);
        let gib = 1u64 << 30;
        let budget = budget(
            policy,
            &[4 * gib, 4 * gib, 256 << 20, 300 << 20, 4 * gib, 4 << 20],
        );
        let mut admitted = Vec::new();
        for index in 0..5 {
            let book = budget.admit(index, &|| false).unwrap();
            admitted.push((book, state(&budget).2));
            budget.release(book.reservation(), 0);
        }
        assert_eq!(
            admitted,
            vec![
                (policy, Some(gib as usize)),
                (streaming, Some(64 * MIB)),
                // A rise within a quarter is ignored.
                (streaming, Some(64 * MIB)),
                (policy, Some(gib as usize)),
                // Below even a streaming reservation, nothing in flight still admits.
                (streaming, Some(MIB)),
            ]
        );
        assert_eq!(state(&budget).1, 0);
    }
}
