//! The live index as a vector set's resolver: which books a filter admits, and which live
//! lines hold the keys a scan returned.
//!
//! A stored vector knows the key of the text it was embedded from and where that text was
//! when the vectors were built — a book and the ordinal of a line in it, a hint. The index
//! knows where the text is now. [`LiveResolver`] is the sidecar's `CandidateResolver` over
//! one [`Searcher`]: for each hit it finds the live lines that hold its key, and describes
//! them by the index — id, section, line hash, facets — so fusion and display never read a
//! value the vectors carried.
//!
//! # Two ways to know a line's key
//!
//! * **The `chunkKey` column**, when the index has one this build uses
//!   ([`SearchEngine::chunk_key_field`](crate::api::search_engine)): every record of a hit
//!   is tried at its hint; a book where one is not is searched once, every line of it, the
//!   nearest to the hint first; and a hit that resolves in none of its books is looked for
//!   once more, with every other unresolved hit of the search, in one pass over every
//!   column — the text moved to another book. Where the pass found each value, and that it
//!   found one nowhere, is remembered for the generation, so a value is passed over the
//!   index for at most once a generation, however many searches hit its vector.
//! * **Recomputed from the text**, for an index whose column was written under another
//!   recipe, which counts as absent: the key of the line at each hint,
//!   and then of the lines within [`RECOMPUTE_REACH`] of a hint that does not hold it, from
//!   their text and sections. No pass over the whole index: a moved text is found near where
//!   it was, or not at all. A book's other lines of a text are the lines of its `lineHash`,
//!   passed over only where their windows cannot join to the text ([`KeySpan`]), within
//!   [`MAX_FAILED_REPEATS`].
//!
//! # Every occurrence, and only the text's
//!
//! A text the library holds in several places is one vector with a record for each, in
//! one book or in several, and each record that resolves is a line of its own: up to
//! [`MAX_LINES_PER_HIT`] per hit, each line once in a search. Without grouping every one is
//! a result; grouping folds them as it folds any lines, by section or by text.
//!
//! A line is returned only once it holds the hit's key by every bit the set stores of it:
//! all 128 in segment format 2, the first 64 in format 3, whose keys read narrowed and are
//! compared by [`ChunkKey::same_text`]. A column value is the key's first 64, so a line
//! found by its column is checked against the key recomputed from its text and its
//! neighbours' before it is returned, and one that fails — a column left stale by whatever
//! wrote the index — is dropped and counted ([`LiveResolver::unverified`]).
//!
//! A short line that shares a neighbour's vector (a format-3 alias) is a record of the
//! neighbour's hit, window `ALIAS_WINDOW`, whose anchor is the short line's own key: it
//! resolves as a first-window record of that key, and comes back as window `ALIAS_WINDOW`.
//! Its line counts toward [`MAX_LINES_PER_HIT`] like any other, and one that moved to another
//! book is looked for there only when the hit resolved no line at all.
//!
//! # A filtered search
//!
//! A filter admits books by what the live index says of them, and the scan reads only the
//! vectors with a record in an admitted book. With the column and a view of the set
//! ([`SetView`]), a filtered search is planned first ([`LiveResolver::plan`]): the texts an
//! admitted book holds and no live record of the set places in it — moved or copied there
//! since the set was built — are looked for in it, and the vectors of those no admitted
//! book's live records reach are named to the sidecar as unreached
//! ([`CandidateResolver::unreached`]), which weighs them besides the scan of the admitted
//! books, each at its own score and none in place of one of the admitted books' hits. The
//! scan itself is the admitted books', whatever moved. See [`crate::semantic_moves`].
//! An unfiltered search plans every book the same way.
//!
//! # What is cached
//!
//! Per generation of the index (a commit is a new one): the books with the facets a filter
//! needs, built on the first filtered search; each book's lines, ordinal to document, for
//! the books asked about last, up to [`BOOK_LINES`] lines; the [`KEY_CACHE`] keys recomputed
//! last, while the library database reads alike; where the passes over the whole column found
//! the [`MOVED_CACHE`] values they looked for last, found or not; the plans of the
//! [`PLAN_CACHE`] filters searched with last, and the unfiltered one. A book's arrivals are
//! kept with the set's view, under the book's postings and its text hash, across generations.

use crate::semantic_keys::{
    keyed_alone_short_at, production_chunking, recompute_chunk_keys_at_with,
    recompute_chunk_keys_with, recompute_window_keys_at_with, KeySpan, WindowKeys,
};
use crate::semantic_moves::{Arrival, Known, Postings, SetView};
use lru::LruCache;
use otzaria_semantic_search::cancellation::CancellationToken;
use otzaria_semantic_search::semantic::chunk_key::ChunkKey;
use otzaria_semantic_search::semantic::chunker::{Chunker, ChunkerConfig};
use otzaria_semantic_search::semantic::oxv::occurrence::ALIAS_WINDOW;
use otzaria_semantic_search::semantic::resolve::{
    BookSet, CandidateResolver, LiveKeySource, RecordRef, ResolveError, ResolvedLine, SlotRef,
    VectorHit, MAX_RECORDS_PER_HIT,
};
use otzaria_semantic_search::semantic::types::{CompiledFilters, SearchFilters};
use rayon::prelude::*;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tantivy::columnar::Column;
use tantivy::schema::{Facet, Field, IndexRecordOption, Value};
use tantivy::{DocAddress, DocSet, Searcher, TantivyDocument, Term, TERMINATED};

mod ranges;

/// How many books' line maps are kept between searches, and how many lines they hold at
/// most: some 12 bytes a line. A page's hits are spread over hundreds of books.
const BOOK_CACHE: usize = 4096;
const BOOK_LINES: usize = 2_000_000;

/// How many lines' recomputed keys are kept between searches: a session's next window, and
/// the foundational books' query, resolve many of the lines the last one did.
const KEY_CACHE: usize = 65_536;

/// The line-source databases' state (library, user books, attached) as a session is keyed by it
/// (`line_source::query_cache_generation`): the keys recomputed under one serve only it.
pub(crate) type LibraryGeneration = [crate::line_source::SourceGeneration; 3];

/// How many filters' scan plans are kept between searches, for one generation of the index.
const PLAN_CACHE: usize = 16;

/// Runs a semantic search's parallel planning and resolving on a pool of its own. On Rayon's
/// global pool, which also builds every lexical search's results, a cold plan kept all the
/// workers busy, and a lexical search started meanwhile waited for the whole plan. A caller
/// already on a pool's worker keeps the pool it chose.
fn on_semantic_pool<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    if rayon::current_thread_index().is_some() {
        return work();
    }
    let pool = POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .thread_name(|index| format!("semantic-plan-{index}"))
            .build()
            .ok()
    });
    match pool {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

#[cfg(test)]
thread_local! {
    /// Set by a test, on its own thread, to make every plan fail as an unreadable index would.
    pub(crate) static FAIL_PLANS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by a test, on its own thread, to make the scan's books unreadable.
    pub(crate) static FAIL_SCANS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by a test to cancel a plan just before it looks texts up in the set.
    pub(crate) static CANCEL_LOOKUPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// [`LIBRARY_ARRIVALS`], as a test sets it.
    pub(crate) static LIBRARY_CAP: std::cell::Cell<usize> =
        const { std::cell::Cell::new(LIBRARY_ARRIVALS) };
    /// Cancel as a worker reports overflow, to exercise cancellation's priority over backoff.
    pub(crate) static CANCEL_ON_WINDOW_OVERFLOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Bound changed-book window discovery without allocating a production-sized fixture.
    pub(crate) static WINDOW_ARRIVAL_CAP: std::cell::Cell<usize> =
        const { std::cell::Cell::new(LIBRARY_ARRIVALS) };
}

/// The most arrivals the plan of unfiltered searches holds: about 20 MB with the view's,
/// some 3% of the library's lines. A set further behind goes unplanned until it is updated.
const LIBRARY_ARRIVALS: usize = 200_000;

/// How many values' places a pass over the whole column found are kept between searches,
/// for one generation of the index.
const MOVED_CACHE: usize = 1024;

/// The most places of one value a pass over the whole column keeps: [`MAX_LINES_PER_HIT`]
/// per book at most, and every book's first before any book's second ([`FairPlaces`]).
const MOVED_PLACES: usize = 1024;

/// How far from its hint a hit's text is looked for, in lines, when keys are recomputed from
/// the stored text: an insertion or a deletion a few lines above it is found; a text moved
/// further, or to another book, is not.
pub(crate) const RECOMPUTE_REACH: usize = 16;

/// The most live lines one hit is resolved to: a boilerplate line can occur thousands of
/// times, lexical search still finds every one, and a semantic result needs a handful.
pub(crate) const MAX_LINES_PER_HIT: usize = MAX_RECORDS_PER_HIT;

/// How many of a hit's repeat candidates may be recomputed without the column and found not to
/// hold its key: reaching it is the only way a candidate that holds it is missed.
pub(crate) const MAX_FAILED_REPEATS: usize = 16;

/// Where a resolved line is: what the page a search shows is hydrated from. The line was
/// held to its hit's whole key before it was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedRecord {
    pub(crate) address: DocAddress,
    /// Which window of the line holds the key: 0 for the text the line is keyed by.
    pub(crate) window: u8,
}

/// What a resolver remembers from one search to the next, for one generation of the index.
#[derive(Default)]
pub(crate) struct ResolverCache {
    generation: u64,
    books: Option<Arc<BookDirectory>>,
    lines: Option<LruCache<Arc<str>, Arc<BookLines>>>,
    /// How many lines the books of `lines` hold.
    book_lines: usize,
    /// Each line's key recomputed from its text, under one state of the library database.
    keys: Option<(LibraryGeneration, LruCache<DocAddress, Option<ChunkKey>>)>,
    /// Each long line's further windows, likewise.
    window_keys: Option<(LibraryGeneration, LruCache<DocAddress, WindowKeys>)>,
    /// Where a pass over the whole column found each value it looked for, every book's first
    /// line before any book's second: not yet held to any key; none for a value found nowhere.
    moved: Option<LruCache<u64, Arc<[DocAddress]>>>,
    /// The most recent filters: a complete plan, or `None` after window-budget overflow.
    /// Both outcomes share the same bound, so unsuccessful filters cannot grow without limit.
    plans: Option<LruCache<PlanKey, CachedPlan>>,
    range_plans: ranges::RangePlanCache,
    /// The plan of unfiltered searches, by view; `None` when they go unplanned.
    library: Option<(u64, Option<Arc<ScanPlan>>)>,
    /// How many books' postings plans walked in this generation.
    #[cfg(test)]
    pub(crate) walks: u64,
    /// How many times plans looked texts up in the set in this generation.
    #[cfg(test)]
    pub(crate) lookups: u64,
    /// How many passes over the whole column searches made in this generation.
    #[cfg(test)]
    pub(crate) passes: u64,
    /// How many keys the search for a text's other lines recomputed, without the column, in
    /// this generation.
    #[cfg(test)]
    pub(crate) recomputes: u64,
    /// The most keys one hit's search for a text's other lines recomputed and found not
    /// held, in this generation.
    #[cfg(test)]
    pub(crate) worst_failures: usize,
}

/// What a scan plan is of: a view of the set, and a filter.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PlanKey {
    view: u64,
    filters: String,
}

/// A remembered planning outcome: `None` backs off after exceeding the window budget.
type CachedPlan = Option<Arc<ScanPlan>>;

/// How a planned search scans and resolves: see [`LiveResolver::plan`].
pub(crate) struct ScanPlan {
    /// What the scan reads: the admitted books, and nothing else; `None` for every book.
    books: Option<BookSet>,
    /// Each text an admitted book holds and no live record of the set places in it, by
    /// column value: the admitted books it is in, in name order, each with the first line
    /// of it that holds it.
    arrivals: PlanArrivals,
    /// The vectors of the arrivals no admitted book's live records reach, sorted: what the
    /// sidecar weighs besides the scan.
    unreached: Vec<SlotRef>,
    /// The generation of the set the slots are of.
    set_generation: u64,
}

impl ResolverCache {
    /// Forget everything of another generation.
    fn at(&mut self, generation: u64) -> &mut Self {
        if self.generation != generation {
            *self = Self {
                generation,
                ..Self::default()
            };
        }
        self
    }

    fn lines(&mut self) -> &mut LruCache<Arc<str>, Arc<BookLines>> {
        self.lines.get_or_insert_with(|| {
            LruCache::new(NonZeroUsize::new(BOOK_CACHE).expect("the cache holds books"))
        })
    }

    /// Keep `lines`, letting go of the books asked about least recently past [`BOOK_LINES`].
    fn keep_book(&mut self, name: Arc<str>, lines: Arc<BookLines>) {
        self.book_lines += lines.docs.len();
        if let Some((_, evicted)) = self.lines().push(name, lines) {
            self.book_lines -= evicted.docs.len();
        }
        while self.book_lines > BOOK_LINES && self.lines().len() > 1 {
            let Some((_, evicted)) = self.lines().pop_lru() else {
                break;
            };
            self.book_lines -= evicted.docs.len();
        }
    }

    fn keys(&mut self, library: LibraryGeneration) -> &mut LruCache<DocAddress, Option<ChunkKey>> {
        if self.keys.as_ref().is_none_or(|(kept, _)| *kept != library) {
            let capacity = NonZeroUsize::new(KEY_CACHE).expect("the cache holds keys");
            self.keys = Some((library, LruCache::new(capacity)));
        }
        &mut self.keys.as_mut().expect("just set").1
    }

    fn window_keys(&mut self, library: LibraryGeneration) -> &mut LruCache<DocAddress, WindowKeys> {
        if self
            .window_keys
            .as_ref()
            .is_none_or(|(kept, _)| *kept != library)
        {
            let capacity = NonZeroUsize::new(KEY_CACHE).expect("the cache holds keys");
            self.window_keys = Some((library, LruCache::new(capacity)));
        }
        &mut self.window_keys.as_mut().expect("just set").1
    }

    fn plans(&mut self) -> &mut LruCache<PlanKey, CachedPlan> {
        self.plans.get_or_insert_with(|| {
            LruCache::new(NonZeroUsize::new(PLAN_CACHE).expect("the cache holds plans"))
        })
    }

    /// Let go of every recomputed key, so a benchmark's next search recomputes its own.
    #[cfg(test)]
    pub(crate) fn forget_keys(&mut self) {
        self.keys = None;
        self.window_keys = None;
    }

    /// Let go of every plan, when the view they were made with is let go.
    pub(crate) fn forget_plans(&mut self) {
        self.plans = None;
        self.range_plans = ranges::RangePlanCache::default();
        self.library = None;
    }

    fn moved(&mut self) -> &mut LruCache<u64, Arc<[DocAddress]>> {
        self.moved.get_or_insert_with(|| {
            LruCache::new(NonZeroUsize::new(MOVED_CACHE).expect("the cache holds values"))
        })
    }
}

/// Every live book of one generation, and what a filter asks of it.
pub(crate) struct BookDirectory {
    books: HashMap<Arc<str>, BookInfo>,
}

#[derive(Clone)]
struct BookInfo {
    facets: Arc<[String]>,
    is_pdf: bool,
}

/// What [`BookInfo`] is read from in one segment, opened once for all its books.
struct BookInfoReaders<'a> {
    searcher: &'a Searcher,
    facets: tantivy::fastfield::FacetReader,
    is_pdf_field: Field,
    /// The `isPdf` column; `None` reads the stored document, for an index that stores it.
    is_pdf: Option<Column<bool>>,
}

impl<'a> BookInfoReaders<'a> {
    fn open(searcher: &'a Searcher, segment_ord: u32) -> Result<Self, ResolveError> {
        let reader = searcher.segment_reader(segment_ord);
        let schema = searcher.schema();
        let is_pdf_field = schema.get_field("isPdf").map_err(index_error)?;
        let entry = schema.get_field_entry(is_pdf_field);
        let is_pdf = if entry.is_stored() || !entry.is_fast() {
            None
        } else {
            reader
                .fast_fields()
                .column_opt::<bool>("isPdf")
                .map_err(index_error)?
        };
        Ok(Self {
            searcher,
            facets: reader.facet_reader("topics").map_err(index_error)?,
            is_pdf_field,
            is_pdf,
        })
    }

    fn book_info(&self, address: DocAddress) -> Result<BookInfo, ResolveError> {
        let mut facet = Facet::default();
        let mut facets = Vec::new();
        for ord in self.facets.facet_ords(address.doc_id) {
            self.facets
                .facet_from_ord(ord, &mut facet)
                .map_err(index_error)?;
            facets.push(facet.to_string());
        }
        facets.sort();
        facets.dedup();
        let is_pdf = match &self.is_pdf {
            Some(column) => column.first(address.doc_id),
            None => {
                let document: TantivyDocument =
                    crate::doc_store::load_document(self.searcher, address).map_err(index_error)?;
                document
                    .get_first(self.is_pdf_field)
                    .and_then(|value| value.as_bool())
            }
        }
        .unwrap_or(false);
        Ok(BookInfo {
            facets: facets.into(),
            is_pdf,
        })
    }
}

type AnchorPositions = Vec<(u64, u32)>;
type AnchorCache = HashMap<Arc<str>, Arc<AnchorPositions>>;

/// One book's live lines: the document of each ordinal, in ordinal order.
pub(crate) struct BookLines {
    name: Arc<str>,
    ordinals: Vec<u32>,
    docs: Vec<DocAddress>,
    info: BookInfo,
    /// The positions that share a value of the book's repeat column with another of its
    /// positions, by that value: what finds the other occurrences of a text the book holds
    /// more than once, which a vector set records once per book. Read on first use; see
    /// [`LiveResolver::repeats`].
    repeats: OnceLock<HashMap<u64, Box<[u32]>>>,
    anchors: OnceLock<AnchorPositions>,
    /// By position, whether a line is keyed from its own short text alone, for the lines
    /// asked so far: read once for as long as the book is kept ([`LiveResolver::keyed_alone_short`]).
    alone: Mutex<HashMap<usize, bool>>,
}

impl BookLines {
    /// The position of `ordinal` among the book's lines.
    fn position(&self, ordinal: u32) -> Option<usize> {
        let dense = self.ordinals.len() as u64 == u64::from(*self.ordinals.last()?) + 1;
        if dense {
            ((ordinal as usize) < self.docs.len()).then_some(ordinal as usize)
        } else {
            self.ordinals.binary_search(&ordinal).ok()
        }
    }

    /// Every position, nearest to `centre` first, ties to the earlier line.
    fn by_distance(&self, centre: usize) -> impl Iterator<Item = usize> + '_ {
        let len = self.docs.len();
        (0..len.max(1)).flat_map(move |step| {
            let before = centre.checked_sub(step).filter(|_| step > 0);
            let after = Some(centre + step).filter(|&at| at < len);
            before.into_iter().chain(after)
        })
    }
}

/// One value's places, of each book its [`MAX_LINES_PER_HIT`] first lines, cut to
/// [`MOVED_PLACES`] by rank in their book, then by the order the books were found in.
#[derive(Default)]
struct FairPlaces {
    /// `(ordinal, place)` per book. A book found after [`MOVED_PLACES`] others is never kept.
    books: Vec<Vec<(u32, DocAddress)>>,
    order: HashMap<Arc<str>, usize>,
}

impl FairPlaces {
    fn push(&mut self, book: Arc<str>, ordinal: u32, place: DocAddress) {
        let at = match self.order.entry(book) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(_) if self.books.len() >= MOVED_PLACES => return,
            Entry::Vacant(entry) => {
                self.books.push(Vec::new());
                *entry.insert(self.books.len() - 1)
            }
        };
        let places = &mut self.books[at];
        places.push((ordinal, place));
        if places.len() >= 2 * MAX_LINES_PER_HIT {
            Self::first_lines(places);
        }
    }

    fn first_lines(places: &mut Vec<(u32, DocAddress)>) {
        places.sort_unstable();
        places.truncate(MAX_LINES_PER_HIT);
    }

    /// Every book's first line, in the order the books were found, then every book's second.
    fn into_places(self) -> Vec<DocAddress> {
        let mut ranked: Vec<(usize, usize, DocAddress)> = Vec::new();
        for (order, mut places) in self.books.into_iter().enumerate() {
            Self::first_lines(&mut places);
            ranked.extend(
                places
                    .into_iter()
                    .enumerate()
                    .map(|(rank, (_, place))| (rank, order, place)),
            );
        }
        ranked.sort_unstable_by_key(|&(rank, order, _)| (rank, order));
        ranked.truncate(MOVED_PLACES);
        ranked.into_iter().map(|(_, _, place)| place).collect()
    }
}

/// The columns a resolver reads, opened once per segment for one search.
struct SegmentColumns {
    id: Column<u64>,
    section: crate::derived_columns::SectionIdColumn,
    line_hash: Column<u64>,
    /// The book's text hash, stamped on every line of it.
    text_hash: Column<u64>,
    chunk_key: Option<Column<u64>>,
}

#[derive(Default)]
pub(crate) struct ResolutionAudit {
    pub records: Vec<RecordAudit>,
    pub reached: HashSet<(u32, u8, [u8; 16])>,
}

#[derive(Default)]
pub(crate) struct RecordAudit {
    pub at_hint: bool,
    pub resolved: bool,
}

/// The sidecar's resolver over one searcher of the live index.
pub(crate) struct LiveResolver<'a> {
    searcher: Searcher,
    chunker: Chunker,
    chunking: ChunkerConfig,
    /// [`index_content`] rather than the searcher's generation: a reload that changed nothing
    /// keeps the caches.
    generation: u64,
    /// Whether the `chunkKey` column is one this build uses; otherwise keys are recomputed.
    column: bool,
    file_path: Field,
    columns: Vec<SegmentColumns>,
    cache: &'a Mutex<ResolverCache>,
    /// Every line this search resolved, by `(file_path, line_id)`, for its page.
    records: Mutex<HashMap<(String, u64), ResolvedRecord>>,
    /// Lines whose column held a hit's key and whose text did not: dropped, and counted.
    rejected: Mutex<HashSet<DocAddress>>,
    /// Each line's key this search recomputed, or found in the cache's.
    keys: Mutex<HashMap<DocAddress, Option<ChunkKey>>>,
    /// Each line's further windows this search recomputed, or found in the cache's.
    window_keys: Mutex<HashMap<DocAddress, WindowKeys>>,
    recomputed_anchors: Mutex<AnchorCache>,
    /// The library database's state the cache's keys may serve, once the caller names it.
    library: Option<LibraryGeneration>,
    /// The plan of each filter this search planned, by [`plan_key`]: a search can query
    /// the foundational books besides its own filter, and each query reads its own plan.
    plans: Vec<(String, Arc<ScanPlan>)>,
    range_plans: Vec<(String, Arc<ranges::RangePlan>)>,
    /// What the ranking takes off a short line found through an alias, so that the best
    /// hit of a line is chosen as the coordinator will score it.
    alias_penalty: f32,
}

/// `searcher`'s segments and their deletes, in order: what a reload that changed neither leaves
/// alike, with every address valid in both searchers.
pub(crate) fn index_content(searcher: &Searcher) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for reader in searcher.segment_readers() {
        (reader.segment_id(), reader.delete_opstamp()).hash(&mut hasher);
    }
    hasher.finish()
}

/// What a plan is kept under for one search: the filter as the sidecar passes it, or `""`
/// for one that filters nothing, which the library's plan serves.
fn plan_key(filters: Option<&SearchFilters>) -> String {
    match filters {
        Some(filters) if !filters.is_empty() => format!("{filters:?}"),
        _ => String::new(),
    }
}

fn index_error(reason: impl std::fmt::Display) -> ResolveError {
    ResolveError::Index {
        reason: reason.to_string(),
    }
}

impl<'a> LiveResolver<'a> {
    /// A resolver over `searcher`, reading its `chunkKey` column when `chunk_key` names one
    /// this build uses.
    #[cfg(test)]
    pub(crate) fn new(
        searcher: Searcher,
        chunk_key: Option<Field>,
        cache: &'a Mutex<ResolverCache>,
    ) -> Result<Self, ResolveError> {
        Self::for_chunking(searcher, chunk_key, cache, production_chunking())
    }

    /// Resolve the selected model's exact recipe. The persisted column and raw
    /// line-hash shortcuts belong to Meivin's recipe and cannot key Pardes text.
    pub(crate) fn for_chunking(
        searcher: Searcher,
        chunk_key: Option<Field>,
        cache: &'a Mutex<ResolverCache>,
        chunking: ChunkerConfig,
    ) -> Result<Self, ResolveError> {
        use std::hash::{Hash, Hasher};
        // Reading ranges and raw lineHash shortcuts below assume this geometry.
        // A future recipe with another geometry needs its own implementation.
        let mut geometry = chunking.clone();
        geometry.embedding_text_version = production_chunking().embedding_text_version;
        geometry.normalization_version = production_chunking().normalization_version;
        if geometry != production_chunking()
            && geometry != production_chunking().anchor()
            && chunking != crate::semantic_keys::next_production_chunking()
            && chunking != crate::semantic_keys::daas_p256_chunking()
        {
            return Err(index_error(
                "live resolver does not support this chunk geometry",
            ));
        }
        let chunk_key = chunk_key
            .filter(|_| chunking.anchor().identity() == production_chunking().anchor().identity());
        let chunker = Chunker::new(chunking.clone()).map_err(index_error)?;
        let mut generation = std::collections::hash_map::DefaultHasher::new();
        (index_content(&searcher), chunking.identity()).hash(&mut generation);
        let schema = searcher.schema();
        let file_path = schema.get_field("filePath").map_err(index_error)?;
        let chunk_key_name = chunk_key.map(|field| schema.get_field_name(field).to_string());
        let columns = searcher
            .segment_readers()
            .iter()
            .map(|reader| {
                let fast = reader.fast_fields();
                Ok(SegmentColumns {
                    id: fast.u64("id").map_err(index_error)?,
                    section: crate::derived_columns::SectionIdColumn::open(reader)
                        .map_err(index_error)?,
                    line_hash: fast.u64("lineHash").map_err(index_error)?,
                    text_hash: fast.u64("textHash").map_err(index_error)?,
                    chunk_key: match &chunk_key_name {
                        Some(name) => fast.column_opt::<u64>(name).map_err(index_error)?,
                        None => None,
                    },
                })
            })
            .collect::<Result<_, ResolveError>>()?;
        Ok(Self {
            generation: generation.finish(),
            searcher,
            chunker,
            chunking,
            column: chunk_key.is_some(),
            file_path,
            columns,
            cache,
            records: Mutex::new(HashMap::new()),
            rejected: Mutex::new(HashSet::new()),
            keys: Mutex::new(HashMap::new()),
            window_keys: Mutex::new(HashMap::new()),
            recomputed_anchors: Mutex::new(HashMap::new()),
            library: None,
            plans: Vec::new(),
            range_plans: Vec::new(),
            alias_penalty: otzaria_semantic_search::config::profiles::DEFAULT_ALIAS_PENALTY,
        })
    }

    #[cfg(test)]
    fn with_chunking(self, chunking: ChunkerConfig) -> Result<Self, ResolveError> {
        let column = self
            .column
            .then(|| self.searcher.schema().get_field("chunkKey").ok())
            .flatten();
        Self::for_chunking(self.searcher.clone(), column, self.cache, chunking)
    }

    fn recipe_line_texts(
        &self,
        searcher: &Searcher,
        addresses: &[DocAddress],
    ) -> anyhow::Result<Vec<String>> {
        crate::semantic_keys::line_texts_for(searcher, addresses, &self.chunking)
    }
    fn recipe_context_window(
        &self,
        len: usize,
        position: usize,
        section: impl Fn(usize) -> Option<u64>,
    ) -> Option<std::ops::RangeInclusive<usize>> {
        crate::semantic_keys::context_window_for(len, position, section, &self.chunking)
    }

    fn generation_id(&self) -> u64 {
        self.generation
    }

    /// Share recomputed keys with the other searches made while the library database is in
    /// `library`, the state the caller's session was keyed by.
    /// Score alias lines with the search's own `RankingProfile::alias_penalty`.
    pub(crate) fn set_alias_penalty(&mut self, penalty: f32) {
        self.alias_penalty = penalty;
    }

    pub(crate) fn share_keys(&mut self, library: LibraryGeneration) {
        self.library = Some(library);
    }

    /// The plan made for `filters`, when one was.
    fn plan_for(&self, filters: Option<&SearchFilters>) -> Option<&ScanPlan> {
        let key = plan_key(filters);
        self.plans
            .iter()
            .find(|(kept, _)| *kept == key)
            .map(|(_, plan)| plan.as_ref())
    }

    fn keep_plan(&mut self, key: String, plan: Option<Arc<ScanPlan>>) {
        self.plans.retain(|(kept, _)| *kept != key);
        if let Some(plan) = plan {
            self.plans.push((key, plan));
        }
    }

    /// The searcher every address this resolver hands out belongs to.
    #[cfg(test)]
    pub(crate) fn searcher(&self) -> &Searcher {
        &self.searcher
    }

    /// Where each line this search resolved is, and the key it was resolved by, by
    /// `(file_path, line_id)`.
    pub(crate) fn records(&self) -> HashMap<(String, u64), ResolvedRecord> {
        std::mem::take(&mut *self.records.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// How many lines this search dropped because their column held a hit's key and their
    /// text, recomputed, did not: each line once, however many hits found it.
    pub(crate) fn unverified(&self) -> u32 {
        let rejected = self.rejected.lock().unwrap_or_else(PoisonError::into_inner);
        rejected.len().min(u32::MAX as usize) as u32
    }

    /// Whether the line at `position` of `book` holds `key` at the width the set stores it,
    /// recomputed from the text this searcher reads: its own and its neighbours' within the
    /// recipe's window.
    fn holds(
        &self,
        book: &BookLines,
        position: usize,
        key: ChunkKey,
    ) -> Result<bool, ResolveError> {
        Ok(self
            .key_at(book, position)?
            .is_some_and(|held| held.same_text(key)))
    }

    /// The key of the line at `position` of `book`, recomputed once per line while the
    /// index and the library database read alike.
    fn key_at(&self, book: &BookLines, position: usize) -> Result<Option<ChunkKey>, ResolveError> {
        let address = book.docs[position];
        if let Some(&key) = self.lock_keys().get(&address) {
            return Ok(key);
        }
        if let Some(library) = self.library {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(&key) = cache.at(self.generation).keys(library).get(&address) {
                drop(cache);
                self.lock_keys().insert(address, key);
                return Ok(key);
            }
        }
        let key = recompute_chunk_keys_with(
            &self.searcher,
            &book.docs,
            position..position + 1,
            &self.chunker,
        )
        .map_err(index_error)?
        .pop()
        .flatten();
        self.remember_keys([(address, key)]);
        Ok(key)
    }

    fn lock_keys(&self) -> std::sync::MutexGuard<'_, HashMap<DocAddress, Option<ChunkKey>>> {
        self.keys.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember_keys(&self, keys: impl IntoIterator<Item = (DocAddress, Option<ChunkKey>)>) {
        let mut cache = self
            .library
            .map(|_| self.cache.lock().unwrap_or_else(PoisonError::into_inner));
        let mut own = self.lock_keys();
        for (address, key) in keys {
            own.insert(address, key);
            if let (Some(cache), Some(library)) = (cache.as_mut(), self.library) {
                cache.at(self.generation).keys(library).put(address, key);
            }
        }
    }

    /// Recompute together the further windows of the lines at `addresses` this search has not
    /// yet; a line whose text cannot be read is left out, and fails where it is asked for.
    fn read_windows(&self, addresses: &[DocAddress]) -> Result<(), ResolveError> {
        let mut wanted: Vec<DocAddress> = {
            let own = self.lock_windows();
            addresses
                .iter()
                .filter(|address| !own.contains_key(address))
                .copied()
                .collect()
        };
        wanted.sort_unstable();
        wanted.dedup();
        if let Some(library) = self.library {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            let shared = cache.at(self.generation).window_keys(library);
            let mut own = self.lock_windows();
            wanted.retain(|address| match shared.get(address) {
                Some(windows) => {
                    own.insert(*address, Arc::clone(windows));
                    false
                }
                None => true,
            });
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let read = on_semantic_pool(|| {
            recompute_window_keys_at_with(&self.searcher, &wanted, &self.chunker)
        })
        .map_err(index_error)?;
        let mut cache = self
            .library
            .map(|_| self.cache.lock().unwrap_or_else(PoisonError::into_inner));
        let mut own = self.lock_windows();
        for (address, windows) in wanted.into_iter().zip(read) {
            let Some(windows) = windows else { continue };
            if let (Some(cache), Some(library)) = (cache.as_mut(), self.library) {
                cache
                    .at(self.generation)
                    .window_keys(library)
                    .put(address, Arc::clone(&windows));
            }
            own.insert(address, windows);
        }
        Ok(())
    }

    fn lock_windows(&self) -> std::sync::MutexGuard<'_, HashMap<DocAddress, WindowKeys>> {
        self.window_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Which window past the first of the line at `position` of `book` holds `key` at the
    /// set's width, recomputed from its text; `None` when none does.
    fn window_of(
        &self,
        book: &BookLines,
        position: usize,
        key: ChunkKey,
    ) -> Result<Option<u8>, ResolveError> {
        let address = book.docs[position];
        self.read_windows(&[address])?;
        let windows = self.lock_windows().get(&address).cloned().ok_or_else(|| {
            index_error(format!(
                "the text of the document at {address:?} is in the library database, which \
                 cannot be read now"
            ))
        })?;
        Ok(windows
            .iter()
            .find(|(_, held)| held.same_text(key))
            .map(|&(window, _)| window))
    }

    /// Read the books [`Self::resolve`] will, in parallel, and recompute together the keys it
    /// is likely to check; whatever fails here is read again, and fails, where it is met.
    fn prefetch(
        &self,
        hits: &[VectorHit],
        admitted: impl Fn(&str) -> bool,
        cancel: &CancellationToken,
    ) {
        let mut names: Vec<&str> = hits
            .iter()
            .flat_map(|hit| hit.records.iter().map(|record| record.book.as_ref()))
            .filter(|&name| admitted(name))
            .collect();
        names.sort_unstable();
        names.dedup();
        let books: HashMap<&str, Arc<BookLines>> = on_semantic_pool(|| {
            names
                .into_par_iter()
                .filter_map(|name| {
                    if cancel.is_cancelled() {
                        return None;
                    }
                    Some((name, self.book(name).ok()??))
                })
                .collect()
        });

        let mut wanted: Vec<(Arc<BookLines>, usize)> = Vec::new();
        let mut repeating: Vec<(Arc<BookLines>, usize, usize)> = Vec::new();
        let mut windowed: Vec<DocAddress> = Vec::new();
        for hit in hits {
            let mut held: Vec<(Arc<BookLines>, usize)> = Vec::new();
            for record in &hit.records {
                let Some(book) = books.get(record.book.as_ref()) else {
                    continue;
                };
                let Some(position) = book.position(record.hint) else {
                    continue;
                };
                // An alias's line holds its anchor, and is no line of the hit's text to repeat.
                if let Some((anchor, _)) = alias_line(record) {
                    if !self.column
                        || self.column_value(book.docs[position]) == Some(anchor.column_value())
                    {
                        wanted.push((Arc::clone(book), position));
                    }
                } else if record.window > 0 {
                    windowed.push(book.docs[position]);
                } else if !self.column {
                    wanted.push((Arc::clone(book), position));
                } else if self.column_value(book.docs[position]) == Some(hit.key.column_value()) {
                    wanted.push((Arc::clone(book), position));
                    held.push((Arc::clone(book), position));
                }
            }
            let room = MAX_LINES_PER_HIT.saturating_sub(held.len());
            repeating.extend(
                held.into_iter()
                    .map(|(book, position)| (book, position, room)),
            );
        }
        let mut unique: HashSet<&str> = HashSet::new();
        let repeat_books: Vec<&Arc<BookLines>> = repeating
            .iter()
            .filter(|(book, _, _)| unique.insert(&book.name))
            .map(|(book, _, _)| book)
            .collect();
        on_semantic_pool(|| {
            repeat_books.par_iter().for_each(|book| {
                self.repeats(book);
            })
        });
        for (book, position, room) in &repeating {
            let Some(value) = self.repeat_value(book.docs[*position]) else {
                continue;
            };
            let Some(positions) = self.repeats(book).get(&value) else {
                continue;
            };
            wanted.extend(
                positions
                    .iter()
                    .map(|&other| other as usize)
                    .filter(|other| other != position)
                    .take(*room)
                    .map(|other| (Arc::clone(book), other)),
            );
        }

        if !windowed.is_empty() && !cancel.is_cancelled() {
            if let Err(error) = self.read_windows(&windowed) {
                log::debug!("semantic windows are checked one by one: {error}");
            }
        }

        let known = self.lock_keys();
        let mut seen: HashSet<DocAddress> = HashSet::new();
        wanted.retain(|(book, position)| {
            let address = book.docs[*position];
            !known.contains_key(&address) && seen.insert(address)
        });
        drop(known);
        if let Some(library) = self.library {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            let shared = cache.at(self.generation).keys(library);
            let mut own = self.lock_keys();
            wanted.retain(|(book, position)| {
                let address = book.docs[*position];
                match shared.get(&address) {
                    Some(&key) => {
                        own.insert(address, key);
                        false
                    }
                    None => true,
                }
            });
        }
        if wanted.is_empty() || cancel.is_cancelled() {
            return;
        }
        let lines: Vec<(&[DocAddress], usize)> = wanted
            .iter()
            .map(|(book, position)| (book.docs.as_slice(), *position))
            .collect();
        match on_semantic_pool(|| {
            recompute_chunk_keys_at_with(&self.searcher, &lines, &self.chunker)
        }) {
            Ok(keys) => self.remember_keys(
                lines
                    .iter()
                    .zip(keys)
                    .filter_map(|(&(docs, position), key)| Some((docs[position], key?))),
            ),
            Err(error) => log::debug!("semantic hits are checked one by one: {error:#}"),
        }
    }

    /// Whether the line at `position` of `book`, whose column holds `key`'s value, holds
    /// `key` itself: checked once per line and search, and remembered when it does not.
    fn verified(
        &self,
        book: &BookLines,
        position: usize,
        key: ChunkKey,
    ) -> Result<bool, ResolveError> {
        let address = book.docs[position];
        if self
            .rejected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&address)
        {
            return Ok(false);
        }
        if self.holds(book, position, key)? {
            return Ok(true);
        }
        log::debug!(
            "The chunkKey column of line {} of {} holds the value of a key its text does not \
             have; the line is not shown for that vector",
            book.ordinals[position],
            book.name
        );
        self.rejected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(address);
        Ok(false)
    }

    /// The live books, built once per generation.
    fn directory(&self) -> Result<Arc<BookDirectory>, ResolveError> {
        let generation = self.generation_id();
        if let Some(books) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(generation)
            .books
            .clone()
        {
            return Ok(books);
        }
        // Each book's first live document, by its postings rather than a pass over every line.
        let mut first: HashMap<Arc<str>, DocAddress> = HashMap::new();
        for (segment_ord, reader) in self.searcher.segment_readers().iter().enumerate() {
            let inverted = reader.inverted_index(self.file_path).map_err(index_error)?;
            let mut terms = inverted.terms().stream().map_err(index_error)?;
            while terms.advance() {
                let name = std::str::from_utf8(terms.key()).map_err(index_error)?;
                if first.contains_key(name) {
                    continue;
                }
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)
                    .map_err(index_error)?;
                let mut doc = postings.doc();
                while doc != TERMINATED && reader.is_deleted(doc) {
                    doc = postings.advance();
                }
                if doc != TERMINATED {
                    first.insert(Arc::from(name), DocAddress::new(segment_ord as u32, doc));
                }
            }
        }
        // Each segment's readers are opened once: opening them per book cost seconds.
        let mut by_segment: HashMap<u32, Vec<(Arc<str>, DocAddress)>> = HashMap::new();
        for (name, address) in first {
            by_segment
                .entry(address.segment_ord)
                .or_default()
                .push((name, address));
        }
        let books = on_semantic_pool(|| {
            by_segment
                .into_par_iter()
                .map(|(segment_ord, books)| {
                    let readers = BookInfoReaders::open(&self.searcher, segment_ord)?;
                    books
                        .into_iter()
                        .map(|(name, address)| Ok((name, readers.book_info(address)?)))
                        .collect::<Result<Vec<_>, ResolveError>>()
                })
                .collect::<Result<Vec<_>, ResolveError>>()
        })?
        .into_iter()
        .flatten()
        .collect();
        let directory = Arc::new(BookDirectory { books });
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(generation)
            .books = Some(Arc::clone(&directory));
        Ok(directory)
    }

    /// What one of a book's documents says of the book: its facets, sorted, and whether it
    /// is a PDF.
    fn book_info(&self, address: DocAddress) -> Result<BookInfo, ResolveError> {
        BookInfoReaders::open(&self.searcher, address.segment_ord)?.book_info(address)
    }

    /// A book's live lines, from its postings and its ids; `None` for a book the index does
    /// not hold.
    fn book(&self, name: &str) -> Result<Option<Arc<BookLines>>, ResolveError> {
        let generation = self.generation_id();
        if let Some(lines) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(generation)
            .lines()
            .get(name)
        {
            return Ok(Some(Arc::clone(lines)));
        }
        let term = Term::from_field_text(self.file_path, name);
        let mut found: Vec<(u32, DocAddress)> = Vec::new();
        for (segment_ord, reader) in self.searcher.segment_readers().iter().enumerate() {
            let inverted = reader.inverted_index(self.file_path).map_err(index_error)?;
            let Some(mut postings) = inverted
                .read_postings(&term, IndexRecordOption::Basic)
                .map_err(index_error)?
            else {
                continue;
            };
            let ids = &self.columns[segment_ord].id;
            let mut doc = postings.doc();
            while doc != TERMINATED {
                if !reader.is_deleted(doc) {
                    if let Some(id) = ids.first(doc) {
                        // Ids compose `bookNumber << 32` and `ordinal + 1`.
                        let ordinal = (id & 0xFFFF_FFFF).saturating_sub(1) as u32;
                        found.push((ordinal, DocAddress::new(segment_ord as u32, doc)));
                    }
                }
                doc = postings.advance();
            }
        }
        if found.is_empty() {
            return Ok(None);
        }
        found.sort_unstable_by_key(|&(ordinal, address)| (ordinal, address));
        found.dedup_by_key(|(ordinal, _)| *ordinal);
        let info = self.book_info(found[0].1)?;
        let name: Arc<str> = Arc::from(name);
        let lines = Arc::new(BookLines {
            name: Arc::clone(&name),
            ordinals: found.iter().map(|&(ordinal, _)| ordinal).collect(),
            docs: found.iter().map(|&(_, address)| address).collect(),
            info,
            repeats: OnceLock::new(),
            anchors: OnceLock::new(),
            alone: Mutex::default(),
        });
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(generation)
            .keep_book(name, Arc::clone(&lines));
        Ok(Some(lines))
    }

    fn column_value(&self, address: DocAddress) -> Option<u64> {
        self.columns[address.segment_ord as usize]
            .chunk_key
            .as_ref()?
            .first(address.doc_id)
    }

    /// The line at `position` of `book`, as the sidecar describes a resolved line.
    fn describe(
        &self,
        hit: usize,
        book: &BookLines,
        position: usize,
        window: u8,
    ) -> Result<ResolvedLine, ResolveError> {
        let address = book.docs[position];
        let columns = &self.columns[address.segment_ord as usize];
        let line_id = columns
            .id
            .first(address.doc_id)
            .ok_or_else(|| index_error(format!("the document at {address:?} has no id")))?;
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                (book.name.to_string(), line_id),
                ResolvedRecord { address, window },
            );
        Ok(ResolvedLine {
            window,
            hit: hit as u32,
            line_id,
            file_path: book.name.to_string(),
            section_id: columns.section.first(address.doc_id).unwrap_or_default(),
            line_hash: columns.line_hash.first(address.doc_id).unwrap_or_default(),
            segment: u64::from(book.ordinals[position]),
            is_pdf: book.info.is_pdf,
            facets: Arc::clone(&book.info.facets),
            title: String::new(),
            reference: String::new(),
        })
    }

    /// The value a line's repeats in its book are found by: its `chunkKey` column value with
    /// the column, the key's own first 64 bits; without one its `lineHash`, which every line
    /// of one text shares once the text has letters enough to have one. `None` for a line
    /// with neither. Only a candidate either way: a repeat is held to the whole key before
    /// it is a line of the hit's.
    fn repeat_value(&self, address: DocAddress) -> Option<u64> {
        let columns = &self.columns[address.segment_ord as usize];
        let value = if self.column {
            columns.chunk_key.as_ref()?.first(address.doc_id)
        } else {
            columns.line_hash.first(address.doc_id)
        }?;
        (value != 0).then_some(value)
    }

    /// `book`'s repeat map: every value of its repeat column that more than one of its
    /// lines holds, with those lines' positions in order. Read once per book and
    /// generation, on the first hit resolved in it.
    fn repeats<'b>(&self, book: &'b BookLines) -> &'b HashMap<u64, Box<[u32]>> {
        book.repeats.get_or_init(|| {
            let mut values: Vec<(u64, u32)> = book
                .docs
                .iter()
                .enumerate()
                .filter_map(|(position, &address)| {
                    Some((self.repeat_value(address)?, position as u32))
                })
                .collect();
            values.sort_unstable();
            values
                .chunk_by(|a, b| a.0 == b.0)
                .filter(|run| run.len() > 1)
                .map(|run| {
                    (
                        run[0].0,
                        run.iter().map(|&(_, position)| position).collect(),
                    )
                })
                .collect()
        })
    }

    /// The other lines of `book` holding `key` as `position` does, sorted: at most `limit`
    /// (not necessarily the first), none `taken`; plus those put off for [`Self::put_off_repeats`].
    /// Without the column candidates share the line's `lineHash`, so a repeat whose own line is
    /// cut otherwise is missed; after a failure [`KeySpan`] skips or puts off the rest.
    #[allow(clippy::too_many_arguments)]
    fn repeats_of(
        &self,
        book: &BookLines,
        position: usize,
        key: ChunkKey,
        window: u8,
        limit: usize,
        taken: &HashSet<DocAddress>,
        budget: &mut usize,
    ) -> Result<(Vec<usize>, Vec<usize>), ResolveError> {
        let Some(value) = self.repeat_value(book.docs[position]) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let Some(positions) = self.repeats(book).get(&value) else {
            return Ok((Vec::new(), Vec::new()));
        };
        if window > 0 {
            let found =
                self.window_repeats(book, position, positions, key, limit, taken, budget)?;
            return Ok((found, Vec::new()));
        }
        // The line's span, read once a candidate has failed.
        let mut span: Option<KeySpan> = None;
        let mut found = Vec::new();
        let mut later = Vec::new();
        for &other in positions.iter() {
            if found.len() == limit {
                break;
            }
            let other = other as usize;
            if other == position || taken.contains(&book.docs[other]) {
                continue;
            }
            if self.column {
                if self.verified(book, other, key)? {
                    found.push(other);
                }
                continue;
            }
            if let Some(span) = &span {
                if let Some(window) = self.window_hashes(book, other) {
                    if !span.admits(&window) {
                        continue;
                    }
                    if !span.leads(&window) {
                        later.push(other);
                        continue;
                    }
                }
            }
            match self.holds_within(book, other, key, budget)? {
                Some(true) => found.push(other),
                Some(false) if span.is_none() => span = Some(self.key_span(book, position)?),
                Some(false) => {}
                None => break,
            }
        }
        Ok((found, later))
    }

    /// [`Self::repeats_of`] for a key past a line's first window: the candidates that share the
    /// line's repeat value are held to its windows, each failure spending `budget`.
    #[allow(clippy::too_many_arguments)]
    fn window_repeats(
        &self,
        book: &BookLines,
        position: usize,
        candidates: &[u32],
        key: ChunkKey,
        limit: usize,
        taken: &HashSet<DocAddress>,
        budget: &mut usize,
    ) -> Result<Vec<usize>, ResolveError> {
        let others: Vec<usize> = candidates
            .iter()
            .map(|&other| other as usize)
            .filter(|&other| other != position && !taken.contains(&book.docs[other]))
            .collect();
        let addresses: Vec<DocAddress> = others
            .iter()
            .take(limit.saturating_add(*budget))
            .map(|&other| book.docs[other])
            .collect();
        self.read_windows(&addresses)?;
        let mut found = Vec::new();
        for other in others {
            if found.len() == limit || *budget == 0 {
                break;
            }
            if self.window_of(book, other, key)?.is_some() {
                found.push(other);
            } else {
                *budget -= 1;
            }
        }
        Ok(found)
    }

    /// The lines of `later`, candidates [`Self::repeats_of`] put off, that hold `key` and are
    /// not `taken`, at most `limit`, while `budget` lasts.
    fn put_off_repeats(
        &self,
        book: &BookLines,
        later: &[usize],
        key: ChunkKey,
        limit: usize,
        taken: &HashSet<DocAddress>,
        budget: &mut usize,
    ) -> Result<Vec<usize>, ResolveError> {
        let mut found = Vec::new();
        for &other in later {
            if found.len() == limit {
                break;
            }
            if taken.contains(&book.docs[other]) {
                continue;
            }
            match self.holds_within(book, other, key, budget)? {
                Some(true) => found.push(other),
                Some(false) => {}
                None => break,
            }
        }
        Ok(found)
    }

    /// Whether the line at `other` of `book` holds `key`, recomputed while `budget` lasts, and
    /// `None` once it is spent.
    fn holds_within(
        &self,
        book: &BookLines,
        other: usize,
        key: ChunkKey,
        budget: &mut usize,
    ) -> Result<Option<bool>, ResolveError> {
        if *budget == 0 {
            return Ok(None);
        }
        #[cfg(test)]
        {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .at(self.generation_id())
                .recomputes += 1;
        }
        let holds = self.holds(book, other, key)?;
        if !holds {
            *budget -= 1;
        }
        Ok(Some(holds))
    }

    /// The text of the lines at `addresses`, as their keys are computed from it.
    fn texts(&self, addresses: &[DocAddress]) -> Result<Vec<String>, ResolveError> {
        self.recipe_line_texts(&self.searcher, addresses)
            .map_err(index_error)
    }

    fn section_of(&self, address: DocAddress) -> Option<u64> {
        self.columns[address.segment_ord as usize]
            .section
            .first(address.doc_id)
    }

    fn line_hash_of(&self, address: DocAddress) -> Option<u64> {
        self.columns[address.segment_ord as usize]
            .line_hash
            .first(address.doc_id)
    }

    /// The span of the key the line at `position` of `book` holds, from its window's
    /// texts: at most five documents.
    fn key_span(&self, book: &BookLines, position: usize) -> Result<KeySpan, ResolveError> {
        if self.chunking.normalization_version != production_chunking().normalization_version
            || self.chunking.embedding_text_version == 4
        {
            return Ok(KeySpan::ANY);
        }
        let address = book.docs[position];
        let own = self.texts(&[address])?.pop().unwrap_or_default();
        if own.trim().chars().count() >= self.chunking.min_meaningful_chars {
            return Ok(KeySpan::ANY);
        }
        let (Some(window), Some(own_hash)) = (
            self.recipe_context_window(book.docs.len(), position, |at| {
                self.section_of(book.docs[at])
            }),
            self.line_hash_of(address),
        ) else {
            return Ok(KeySpan::ANY);
        };
        let addresses: Vec<DocAddress> = window.map(|at| book.docs[at]).collect();
        let texts = self.texts(&addresses)?;
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        Ok(KeySpan::joined(&texts, own_hash))
    }

    /// The [`context_window`] of each `(book, line id, address)` as a short line there is
    /// keyed over; `None` for a PDF's line, one the book does not hold there, or a line alone.
    pub(crate) fn short_line_windows(
        &self,
        lines: &[(&str, u64, DocAddress)],
    ) -> Result<Vec<Option<Vec<DocAddress>>>, ResolveError> {
        lines
            .iter()
            .map(|&(name, id, address)| {
                let Some(book) = self.book(name)? else {
                    return Ok(None);
                };
                let ordinal = (id & 0xFFFF_FFFF).saturating_sub(1) as u32;
                let Some(position) = book.position(ordinal) else {
                    return Ok(None);
                };
                if book.info.is_pdf || book.docs[position] != address {
                    return Ok(None);
                }
                let window = self.recipe_context_window(book.docs.len(), position, |at| {
                    self.section_of(book.docs[at])
                });
                Ok(window
                    .filter(|window| window.start() != window.end())
                    .map(|window| book.docs[window].to_vec()))
            })
            .collect()
    }

    /// The `lineHash`es of the window the line at `position` of `book` is keyed over were it
    /// short, from the columns alone; `None` when they cannot say.
    fn window_hashes(&self, book: &BookLines, position: usize) -> Option<Vec<u64>> {
        self.recipe_context_window(book.docs.len(), position, |at| {
            self.section_of(book.docs[at])
        })?
        .map(|at| self.line_hash_of(book.docs[at]))
        .collect()
    }

    /// Which window of the line at `position` holds `key` as `record` describes it: where a
    /// record's role is held to its line, and so where a new role is taught.
    fn record_at(
        &self,
        book: &BookLines,
        position: usize,
        key: ChunkKey,
        record: &RecordRef,
    ) -> Result<Option<u8>, ResolveError> {
        if record.window == ALIAS_WINDOW {
            let Some((anchor, line)) = alias_line(record) else {
                return Ok(None);
            };
            return Ok(self
                .record_at(book, position, anchor, &line)?
                .map(|_| ALIAS_WINDOW));
        }
        if record.window == 0 {
            return Ok(self
                .at_hint(book, key, 0, book.ordinals[position])?
                .map(|(_, window)| window));
        }
        self.window_of(book, position, key)
    }

    fn anchor_candidates(
        &self,
        book: &BookLines,
        anchor: ChunkKey,
        cancel: &CancellationToken,
    ) -> Result<Vec<usize>, ResolveError> {
        let select = |values: &[(u64, u32)]| {
            let value = anchor.column_value();
            let start = values.partition_point(|&(held, _)| held < value);
            values[start..]
                .iter()
                .take_while(|&&(held, _)| held == value)
                .map(|&(_, position)| position as usize)
                .collect()
        };
        if self.column {
            if let Some(values) = book.anchors.get() {
                return Ok(select(values));
            }
            let mut values = Vec::with_capacity(book.docs.len());
            for (position, &address) in book.docs.iter().enumerate() {
                if position.is_multiple_of(4096) && cancel.is_cancelled() {
                    return Err(ResolveError::Cancelled);
                }
                if let Some(value) = self.column_value(address) {
                    values.push((value, position as u32));
                }
            }
            values.sort_unstable();
            let selected = select(&values);
            let _ = book.anchors.set(values);
            return Ok(selected);
        }
        if let Some(values) = self
            .recomputed_anchors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&book.name)
        {
            return Ok(select(values));
        }
        let cached: Option<Vec<_>> = {
            let own = self.lock_keys();
            book.docs
                .iter()
                .map(|address| own.get(address).copied())
                .collect()
        };
        let keys = if let Some(keys) = cached {
            keys
        } else {
            let mut keys = Vec::with_capacity(book.docs.len());
            for start in (0..book.docs.len()).step_by(1024) {
                if cancel.is_cancelled() {
                    return Err(ResolveError::Cancelled);
                }
                keys.extend(
                    on_semantic_pool(|| {
                        recompute_chunk_keys_with(
                            &self.searcher,
                            &book.docs,
                            start..(start + 1024).min(book.docs.len()),
                            &self.chunker,
                        )
                    })
                    .map_err(index_error)?,
                );
            }
            self.remember_keys(book.docs.iter().copied().zip(keys.iter().copied()));
            keys
        };
        let mut values: Vec<_> = keys
            .iter()
            .enumerate()
            .filter_map(|(position, key)| Some((key.as_ref()?.column_value(), position as u32)))
            .collect();
        values.sort_unstable();
        let selected = select(&values);
        self.recomputed_anchors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(Arc::clone(&book.name), Arc::new(values));
        Ok(selected)
    }

    fn search_record(
        &self,
        book: &BookLines,
        key: ChunkKey,
        record: &RecordRef,
        limit: usize,
        taken: &HashSet<DocAddress>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(usize, u8)>, ResolveError> {
        if cancel.is_cancelled() {
            return Err(ResolveError::Cancelled);
        }
        if record.window == ALIAS_WINDOW {
            let Some((anchor, line)) = alias_line(record) else {
                return Ok(Vec::new());
            };
            let found = self.search_record(book, anchor, &line, limit, taken, cancel)?;
            return Ok(found
                .into_iter()
                .map(|(position, _)| (position, ALIAS_WINDOW))
                .collect());
        }
        let anchor = if record.window == 0 && (self.column || record.anchor.is_some()) {
            key
        } else if let Some(anchor) = record.anchor.filter(|_| record.window > 0) {
            anchor
        } else {
            return self.search_book(book, key, record.window, record.hint, limit, taken, cancel);
        };
        let mut candidates = self.anchor_candidates(book, anchor, cancel)?;
        if record.window > 0 {
            if let Some(position) = book.position(record.hint) {
                if !candidates.contains(&position) {
                    candidates.push(position);
                }
            }
        }
        candidates.sort_unstable_by_key(|&position| {
            (book.ordinals[position].abs_diff(record.hint), position)
        });
        let mut found = Vec::new();
        for batch in candidates.chunks(64) {
            if cancel.is_cancelled() {
                return Err(ResolveError::Cancelled);
            }
            let addresses: Vec<_> = batch
                .iter()
                .filter(|&&position| !taken.contains(&book.docs[position]))
                .map(|&position| book.docs[position])
                .collect();
            if record.window > 0 {
                self.read_windows(&addresses)?;
            }
            for &position in batch {
                if taken.contains(&book.docs[position]) {
                    continue;
                }
                if let Some(window) = self.record_at(book, position, key, record)? {
                    found.push((position, window));
                    if found.len() == limit {
                        return Ok(found);
                    }
                }
            }
        }
        if found.is_empty() && record.window > 0 {
            return self.search_book(book, key, record.window, record.hint, limit, taken, cancel);
        }
        Ok(found)
    }

    /// Where the runtime reaches each of `name`'s `records`. `line_keys` are every line's keys
    /// by window, at the width the set stores a key (narrowed in segment format 3).
    pub(crate) fn audit_records(
        &self,
        name: &str,
        records: &[(ChunkKey, RecordRef)],
        line_keys: &[Vec<(u8, [u8; 16])>],
        cancel: &CancellationToken,
    ) -> Result<ResolutionAudit, ResolveError> {
        self.lock_keys().clear();
        self.lock_windows().clear();
        self.rejected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.recomputed_anchors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let Some(book) = self.book(name)? else {
            return Ok(ResolutionAudit {
                records: (0..records.len()).map(|_| RecordAudit::default()).collect(),
                ..ResolutionAudit::default()
            });
        };
        if line_keys.len() != book.docs.len() {
            return Err(index_error(
                "the audit's line keys do not match the live book",
            ));
        }
        // The validator already keyed this book from its text, at the set's key width.
        self.remember_keys(book.docs.iter().copied().zip(line_keys.iter().map(|keys| {
            keys.iter()
                .find(|(window, _)| *window == 0)
                .map(|(_, key)| ChunkKey(*key))
        })));
        self.lock_windows()
            .extend(book.docs.iter().copied().zip(line_keys.iter().map(|keys| {
                keys.iter()
                    .filter(|(window, _)| *window > 0)
                    .map(|&(window, key)| (window, ChunkKey(key)))
                    .collect::<Vec<_>>()
                    .into()
            })));
        // Index every actual window once by its parent's lookup value and exact key.
        // Searching each repeated parent separately would expand N records into N² places.
        type Family = (u64, ChunkKey, bool);
        let mut families: HashMap<Family, Vec<(u32, u8)>> = HashMap::new();
        for (position, keys) in line_keys.iter().enumerate() {
            if position.is_multiple_of(4096) && cancel.is_cancelled() {
                return Err(ResolveError::Cancelled);
            }
            let parent = if self.column {
                self.column_value(book.docs[position])
            } else {
                keys.iter()
                    .find(|(window, _)| *window == 0)
                    .map(|(_, key)| ChunkKey(*key).column_value())
            };
            let Some(parent) = parent else {
                continue;
            };
            for &(window, key) in keys {
                families
                    .entry((parent, ChunkKey(key), window > 0))
                    .or_default()
                    .push((book.ordinals[position], window));
            }
        }
        let mut audit = ResolutionAudit {
            records: Vec::with_capacity(records.len()),
            reached: HashSet::new(),
        };
        let mut searched = HashMap::<Family, bool>::new();
        let mut nearby = HashMap::new();
        for &(key, ref record) in records {
            if cancel.is_cancelled() {
                return Err(ResolveError::Cancelled);
            }
            // An alias is audited as its short line's own record: that line, by its key.
            let aliased = alias_line(record);
            let (key, record) = match &aliased {
                Some((anchor, line)) => (*anchor, line),
                None if record.window == ALIAS_WINDOW => {
                    audit.records.push(RecordAudit::default());
                    continue;
                }
                None => (key, record),
            };
            let at_hint = if let Some(position) = book.position(record.hint) {
                self.record_at(&book, position, key, record)?
                    .map(|window| {
                        audit.reached.insert((record.hint, window, key.0));
                    })
                    .is_some()
            } else {
                false
            };
            let parent = if record.window == 0 && (self.column || record.anchor.is_some()) {
                Some(key)
            } else {
                record.anchor.filter(|_| record.window > 0)
            };
            let canonical = if let Some(parent) = parent {
                let family = (parent.column_value(), key, record.window > 0);
                *searched.entry(family).or_insert_with(|| {
                    let Some(places) = families.get(&family) else {
                        return false;
                    };
                    audit.reached.extend(
                        places
                            .iter()
                            .map(|&(ordinal, window)| (ordinal, window, key.0)),
                    );
                    !places.is_empty()
                })
            } else {
                false
            };
            let needs_nearby = parent.is_none() || (!canonical && !at_hint && record.window > 0);
            let found_nearby = if needs_nearby {
                let family = (key, record.window > 0, record.hint);
                if let Some(&resolved) = nearby.get(&family) {
                    resolved
                } else {
                    let found = self.search_book(
                        &book,
                        key,
                        record.window,
                        record.hint,
                        usize::MAX,
                        &HashSet::new(),
                        cancel,
                    )?;
                    audit.reached.extend(
                        found
                            .iter()
                            .map(|&(position, window)| (book.ordinals[position], window, key.0)),
                    );
                    nearby.insert(family, !found.is_empty());
                    !found.is_empty()
                }
            } else {
                false
            };
            audit.records.push(RecordAudit {
                at_hint,
                resolved: at_hint || canonical || found_nearby,
            });
        }
        Ok(audit)
    }

    /// The position the record at `hint` names, and the window of it, when that line holds
    /// `key` at the set's width; a key past the first window is held to the line's windows.
    fn at_hint(
        &self,
        book: &BookLines,
        key: ChunkKey,
        window: u8,
        hint: u32,
    ) -> Result<Option<(usize, u8)>, ResolveError> {
        let Some(position) = book.position(hint) else {
            return Ok(None);
        };
        if window > 0 {
            return Ok(self
                .window_of(book, position, key)?
                .map(|held| (position, held)));
        }
        let holds = if self.column {
            self.column_value(book.docs[position]) == Some(key.column_value())
                && self.verified(book, position, key)?
        } else {
            self.holds(book, position, key)?
        };
        Ok(holds.then_some((position, 0)))
    }

    /// Up to `limit` lines of `book` not `taken` that hold `key`, nearest `hint` first, with
    /// their window: by column, or within [`RECOMPUTE_REACH`] when recomputing or windowed.
    #[allow(clippy::too_many_arguments)]
    fn search_book(
        &self,
        book: &BookLines,
        key: ChunkKey,
        window: u8,
        hint: u32,
        limit: usize,
        taken: &HashSet<DocAddress>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(usize, u8)>, ResolveError> {
        if cancel.is_cancelled() {
            return Err(ResolveError::Cancelled);
        }
        let centre = book
            .position(hint)
            .unwrap_or_else(|| book.ordinals.partition_point(|&ordinal| ordinal < hint))
            .min(book.docs.len() - 1);
        let mut found = Vec::new();
        if window > 0 {
            let near: Vec<usize> = book
                .by_distance(centre)
                .take(2 * RECOMPUTE_REACH + 1)
                .filter(|&position| !taken.contains(&book.docs[position]))
                .collect();
            // The nearest few first: a line moved by an insertion above it is found there,
            // without reading the whole reach.
            let (close, far) = near.split_at(near.len().min(5));
            for batch in [close, far] {
                let addresses: Vec<DocAddress> =
                    batch.iter().map(|&position| book.docs[position]).collect();
                self.read_windows(&addresses)?;
                for &position in batch {
                    if found.len() == limit {
                        return Ok(found);
                    }
                    if let Some(held) = self.window_of(book, position, key)? {
                        found.push((position, held));
                    }
                }
            }
            return Ok(found);
        }
        if self.column {
            let wanted = key.column_value();
            for position in book.by_distance(centre) {
                if found.len() == limit {
                    break;
                }
                let address = book.docs[position];
                if !taken.contains(&address)
                    && self.column_value(address) == Some(wanted)
                    && self.verified(book, position, key)?
                {
                    found.push((position, 0));
                }
            }
            return Ok(found);
        }
        let start = centre.saturating_sub(RECOMPUTE_REACH);
        let end = (centre + RECOMPUTE_REACH + 1).min(book.docs.len());
        let keys = on_semantic_pool(|| {
            recompute_chunk_keys_with(&self.searcher, &book.docs, start..end, &self.chunker)
        })
        .map_err(index_error)?;
        found.extend(
            keys.iter()
                .enumerate()
                .filter(|(offset, line)| {
                    line.is_some_and(|line| line.same_text(key))
                        && !taken.contains(&book.docs[start + offset])
                })
                .map(|(offset, _)| (start + offset, 0)),
        );
        found.sort_by_key(|&(position, _)| (position.abs_diff(centre), position));
        found.truncate(limit);
        Ok(found)
    }

    /// One pass over every `chunkKey` column for the values `wanted` holds: where each
    /// is, every book's first line before any book's second ([`FairPlaces`]).
    fn find_everywhere(
        &self,
        wanted: &HashSet<u64>,
        cancel: &CancellationToken,
    ) -> Result<HashMap<u64, Vec<DocAddress>>, ResolveError> {
        let mut found: HashMap<u64, FairPlaces> = HashMap::new();
        for (segment_ord, reader) in self.searcher.segment_readers().iter().enumerate() {
            let Some(column) = &self.columns[segment_ord].chunk_key else {
                continue;
            };
            let paths = reader
                .fast_fields()
                .str("filePath")
                .map_err(index_error)?
                .ok_or_else(|| index_error("the index has no filePath column"))?;
            // By name, so a book is one book whatever segments hold it.
            let mut names: HashMap<u64, Arc<str>> = HashMap::new();
            for (checked, doc) in reader.doc_ids_alive().enumerate() {
                if checked % 65_536 == 0 && cancel.is_cancelled() {
                    return Err(ResolveError::Cancelled);
                }
                let Some(value) = column.first(doc) else {
                    continue;
                };
                if value == 0 || !wanted.contains(&value) {
                    continue;
                }
                let Some(ord) = paths.term_ords(doc).next() else {
                    continue;
                };
                let book = match names.get(&ord) {
                    Some(book) => Arc::clone(book),
                    None => {
                        let mut name = String::new();
                        paths.ord_to_str(ord, &mut name).map_err(index_error)?;
                        let book: Arc<str> = name.into();
                        names.insert(ord, Arc::clone(&book));
                        book
                    }
                };
                // Ids compose `bookNumber << 32` and `ordinal + 1`.
                let ordinal = self.columns[segment_ord]
                    .id
                    .first(doc)
                    .map_or(u32::MAX, |id| (id & 0xFFFF_FFFF).saturating_sub(1) as u32);
                found.entry(value).or_default().push(
                    book,
                    ordinal,
                    DocAddress::new(segment_ord as u32, doc),
                );
            }
        }
        Ok(found
            .into_iter()
            .map(|(value, places)| (value, places.into_places()))
            .collect())
    }

    fn moved_places(
        &self,
        values: &HashSet<u64>,
        cancel: &CancellationToken,
    ) -> Result<HashMap<u64, Arc<[DocAddress]>>, ResolveError> {
        let mut found = HashMap::new();
        let mut wanted = HashSet::new();
        {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            let moved = cache.at(self.generation_id()).moved();
            for &value in values {
                if let Some(places) = moved.get(&value) {
                    found.insert(value, Arc::clone(places));
                } else {
                    wanted.insert(value);
                }
            }
        }
        if !wanted.is_empty() {
            let mut passed = self.find_everywhere(&wanted, cancel)?;
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            let moved = cache.at(self.generation_id()).moved();
            for value in wanted {
                let places: Arc<[DocAddress]> = passed.remove(&value).unwrap_or_default().into();
                moved.put(value, Arc::clone(&places));
                found.insert(value, places);
            }
        }
        Ok(found)
    }

    /// Whether a line holds a key in the `chunkKey` column, so its text is not blank. `false`
    /// without the column.
    fn column_keyed(&self, address: DocAddress) -> bool {
        self.columns[address.segment_ord as usize]
            .chunk_key
            .as_ref()
            .and_then(|column| column.first(address.doc_id))
            .is_some_and(|value| value != 0)
    }

    /// Whether a live line beside this one in its segment is of its section and holds a key in
    /// the column: then this line borrows its text, and is not keyed from its own short text
    /// alone ([`crate::semantic_keys::keyed_alone_short`]), without reading either. A book's
    /// lines are written in order, so this answers for nearly every line that is not alone.
    fn beside_keyed(&self, address: DocAddress) -> bool {
        if self.chunker.config().context_window_lines == 0 {
            return false;
        }
        let reader = self.searcher.segment_reader(address.segment_ord);
        let section = &self.columns[address.segment_ord as usize].section;
        let Some(own) = section.first(address.doc_id) else {
            return false;
        };
        [address.doc_id.checked_sub(1), address.doc_id.checked_add(1)]
            .into_iter()
            .flatten()
            .filter(|&doc| doc < reader.max_doc() && !reader.is_deleted(doc))
            .any(|doc| {
                section.first(doc) == Some(own)
                    && self.column_keyed(DocAddress::new(address.segment_ord, doc))
            })
    }

    /// Whether each line at `positions` of `book` is keyed from its own short text alone
    /// ([`crate::semantic_keys::keyed_alone_short`]), reading together only the lines the
    /// columns do not answer for, each once for as long as the book is kept. `None` while a
    /// line it depends on cannot be read: that answer is not kept, so the line is read again
    /// once its text can be (Otzaria/otzaria#7318).
    fn keyed_alone_short(
        &self,
        book: &BookLines,
        positions: &[usize],
    ) -> Result<Vec<Option<bool>>, ResolveError> {
        let mut answers: Vec<Option<bool>> = {
            let alone = book.alone.lock().unwrap_or_else(PoisonError::into_inner);
            positions
                .iter()
                .map(|position| alone.get(position).copied())
                .collect()
        };
        let unknown: Vec<usize> = positions
            .iter()
            .zip(&answers)
            .filter(|(_, answer)| answer.is_none())
            .map(|(&position, _)| position)
            .collect();
        if !unknown.is_empty() {
            let read = keyed_alone_short_at(
                &self.searcher,
                &book.docs,
                &unknown,
                |address| {
                    self.columns[address.segment_ord as usize]
                        .section
                        .first(address.doc_id)
                },
                |address| self.column_keyed(address),
                &self.chunker,
            )
            .map_err(index_error)?;
            let mut read = read.into_iter();
            let mut alone = book.alone.lock().unwrap_or_else(PoisonError::into_inner);
            for (&position, answer) in positions.iter().zip(&mut answers) {
                if answer.is_none() {
                    *answer = read.next().flatten();
                    if let Some(is_alone) = *answer {
                        alone.insert(position, is_alone);
                    }
                }
            }
        }
        Ok(answers)
    }

    /// The book a document belongs to, and its position among the book's lines.
    fn locate(&self, address: DocAddress) -> Result<Option<(Arc<BookLines>, usize)>, ResolveError> {
        let Some(name) = self.book_of(address)? else {
            return Ok(None);
        };
        let Some(book) = self.book(&name)? else {
            return Ok(None);
        };
        let ordinal = self.columns[address.segment_ord as usize]
            .id
            .first(address.doc_id)
            .map(|id| (id & 0xFFFF_FFFF).saturating_sub(1) as u32);
        let position = match ordinal.and_then(|ordinal| book.position(ordinal)) {
            Some(position) if book.docs[position] == address => Some(position),
            // A book that holds an ordinal twice keeps one document of it.
            _ => book.docs.iter().position(|doc| *doc == address),
        };
        Ok(position.map(|position| (book, position)))
    }

    /// The book a document belongs to, by its `filePath`.
    fn book_of(&self, address: DocAddress) -> Result<Option<String>, ResolveError> {
        let reader = self.searcher.segment_reader(address.segment_ord);
        let paths = reader
            .fast_fields()
            .str("filePath")
            .map_err(index_error)?
            .ok_or_else(|| index_error("the index has no filePath column"))?;
        let Some(ord) = paths.term_ords(address.doc_id).next() else {
            return Ok(None);
        };
        let mut name = String::new();
        paths.ord_to_str(ord, &mut name).map_err(index_error)?;
        Ok(Some(name))
    }
}

/// How much of the live index a vector set covers: see [`LiveResolver::coverage`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    /// Live lines the recipe embeds: the lines a vector could exist for.
    pub(crate) keyed_lines: u64,
    /// Those whose key the set holds.
    pub(crate) covered_lines: u64,
    /// Books with a keyed line.
    pub(crate) books_live: u32,
    /// Books with a covered line.
    pub(crate) books_covered: u32,
    /// The `filePath` of each book with a covered line, sorted. A line keyed from its own
    /// short text alone covers no book ([`crate::semantic_keys::keyed_alone_short`]).
    pub(crate) covered_books: Vec<String>,
}

/// One book as [`LiveResolver::coverage`] counts it.
#[derive(Clone, Default)]
struct BookCoverage {
    keyed: bool,
    covered: bool,
    /// Until a line covers the book: its covered lines that may be alone in their section,
    /// and so keyed from their own short text alone.
    candidates: Vec<DocAddress>,
}

impl BookCoverage {
    fn cover(&mut self, address: DocAddress, may_be_alone: bool) {
        if may_be_alone {
            self.candidates.push(address);
        } else {
            self.covered = true;
            self.candidates = Vec::new();
        }
    }

    fn merge(&mut self, other: BookCoverage) {
        self.keyed |= other.keyed;
        self.covered |= other.covered;
        if self.covered {
            self.candidates = Vec::new();
        } else {
            self.candidates.extend(other.candidates);
        }
    }
}

impl LiveResolver<'_> {
    /// Whether this resolver reads keys from the `chunkKey` column.
    pub(crate) fn has_column(&self) -> bool {
        self.column
    }

    /// The live lines the recipe embeds, how many of them `keys` holds, and the books with
    /// one it holds: `keys` are the column values of every key of a vector set, sorted. From
    /// the column, one pass over it;
    /// without one, every book's keys recomputed from its stored text, which reads the
    /// whole store.
    pub(crate) fn coverage(
        &self,
        keys: &[u64],
        cancel: &CancellationToken,
    ) -> Result<Coverage, ResolveError> {
        // Per book: whether a line is keyed, whether one covers it, and, until one does, its
        // covered lines that may be alone in their section: a line keyed from its own short
        // text alone is one of them, and covers no book (`keyed_alone_short`).
        let mut books: HashMap<String, BookCoverage> = HashMap::new();
        let mut coverage = Coverage::default();
        let mut count = |book: &mut BookCoverage, value: u64, address: DocAddress| {
            coverage.keyed_lines += 1;
            book.keyed = true;
            if keys.binary_search(&value).is_ok() {
                coverage.covered_lines += 1;
                if !book.covered {
                    book.cover(address, !self.beside_keyed(address));
                }
            }
        };
        if self.column {
            for (segment_ord, reader) in self.searcher.segment_readers().iter().enumerate() {
                let Some(column) = &self.columns[segment_ord].chunk_key else {
                    continue;
                };
                let paths = reader
                    .fast_fields()
                    .str("filePath")
                    .map_err(index_error)?
                    .ok_or_else(|| index_error("the index has no filePath column"))?;
                let mut by_ord = vec![BookCoverage::default(); paths.num_terms()];
                for (checked, doc) in reader.doc_ids_alive().enumerate() {
                    if checked % 65_536 == 0 && cancel.is_cancelled() {
                        return Err(ResolveError::Cancelled);
                    }
                    let (Some(value), Some(ord)) = (column.first(doc), paths.term_ords(doc).next())
                    else {
                        continue;
                    };
                    if value != 0 {
                        let address = DocAddress::new(segment_ord as u32, doc);
                        count(&mut by_ord[ord as usize], value, address);
                    }
                }
                let mut name = String::new();
                for (ord, read) in by_ord.into_iter().enumerate() {
                    if read.keyed {
                        name.clear();
                        paths
                            .ord_to_str(ord as u64, &mut name)
                            .map_err(index_error)?;
                        books.entry(name.clone()).or_default().merge(read);
                    }
                }
            }
        } else {
            for name in self.directory()?.books.keys() {
                if cancel.is_cancelled() {
                    return Err(ResolveError::Cancelled);
                }
                let Some(lines) = self.book(name)? else {
                    continue;
                };
                // LibraryDb text normalization uses Rayon inside this helper too.
                let book_keys = on_semantic_pool(|| {
                    recompute_chunk_keys_with(
                        &self.searcher,
                        &lines.docs,
                        0..lines.docs.len(),
                        &self.chunker,
                    )
                })
                .map_err(index_error)?;
                let book = books.entry(name.to_string()).or_default();
                for (position, key) in book_keys.into_iter().enumerate() {
                    if let Some(key) = key {
                        count(book, key.column_value(), lines.docs[position]);
                    }
                }
            }
        }
        // Read only for a book no other line covers: its candidates together, a batch at a
        // time, until one is more than a short line's own text — or is not known to be, as a
        // line that cannot be read now, or one the book's lines do not hold (a book that
        // holds an ordinal twice keeps one document of it), covers as it did. The books side
        // by side: a library of many small personal books has a few candidates in each.
        let pending: Vec<(&String, Vec<DocAddress>)> = books
            .iter_mut()
            .filter(|(_, book)| !book.candidates.is_empty())
            .map(|(name, book)| (name, std::mem::take(&mut book.candidates)))
            .collect();
        let covering = on_semantic_pool(|| {
            pending
                .par_iter()
                .map(|(name, candidates)| {
                    let Some(lines) = self.book(name)? else {
                        return Ok(Some(name.to_string()));
                    };
                    let at: HashMap<DocAddress, usize> = lines
                        .docs
                        .iter()
                        .enumerate()
                        .map(|(position, &address)| (address, position))
                        .collect();
                    let Some(positions) = candidates
                        .iter()
                        .map(|address| at.get(address).copied())
                        .collect::<Option<Vec<usize>>>()
                    else {
                        return Ok(Some(name.to_string()));
                    };
                    let found = positions
                        .par_chunks(256)
                        .map(|batch| {
                            if cancel.is_cancelled() {
                                return Err(ResolveError::Cancelled);
                            }
                            Ok(self
                                .keyed_alone_short(&lines, batch)?
                                .iter()
                                .any(|answer| *answer != Some(true)))
                        })
                        .find_any(|covers| !matches!(covers, Ok(false)));
                    match found {
                        Some(Err(err)) => Err(err),
                        Some(Ok(_)) => Ok(Some(name.to_string())),
                        None => Ok(None),
                    }
                })
                .collect::<Result<Vec<_>, ResolveError>>()
        })?;
        for name in covering.into_iter().flatten() {
            if let Some(book) = books.get_mut(&name) {
                book.covered = true;
            }
        }
        coverage.books_live = books.values().filter(|book| book.keyed).count() as u32;
        coverage.covered_books = books
            .into_iter()
            .filter(|(_, book)| book.covered)
            .map(|(name, _)| name)
            .collect();
        coverage.covered_books.sort_unstable();
        coverage.books_covered = coverage.covered_books.len() as u32;
        Ok(coverage)
    }
}

impl LiveResolver<'_> {
    /// Plan this search's scan over the set `view` describes, for `filters` or, with none,
    /// for every book ([`Self::plan_library`]). `None` without the column. Kept per index
    /// generation, view and filter.
    pub(crate) fn plan(
        &mut self,
        filters: &SearchFilters,
        view: &SetView,
        cancel: &CancellationToken,
    ) -> Result<Option<Arc<ScanPlan>>, ResolveError> {
        if ranges::active(Some(filters)) {
            self.plan_ranges(filters, view, cancel)?;
            return Ok(None);
        }
        if !self.column {
            return Ok(None);
        }
        let Some(compiled) = filters.compile() else {
            return self.plan_library(view, cancel);
        };
        #[cfg(test)]
        if FAIL_PLANS.with(std::cell::Cell::get) {
            return Err(index_error("a test made planning fail"));
        }
        let generation = self.generation_id();
        let key = PlanKey {
            view: view.id(),
            filters: format!("{filters:?}"),
        };
        let kept = {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            let cache = cache.at(generation);
            cache.plans().get(&key).cloned()
        };
        if let Some(plan) = kept {
            self.keep_plan(plan_key(Some(filters)), plan.clone());
            return Ok(plan);
        }

        let directory = self.directory()?;
        // In name order, not the directory's: an arrival is looked for in its books in this
        // order, and when they hold more of its lines than a hit resolves to, the order is
        // which of them come back.
        let mut admitted: Vec<&Arc<str>> = directory
            .books
            .iter()
            .filter(|(name, info)| compiled.matches_book(name, &info.facets, info.is_pdf))
            .map(|(name, _)| name)
            .collect();
        admitted.sort();

        // Read postings lazily too: after overflow the remaining books need no term lookups.
        // A PDF's lines are keyed 0: it holds no text of the set's.
        let books = admitted
            .par_iter()
            .filter(|name| !directory.books[**name].is_pdf)
            .map(|name| {
                self.postings(name)
                    .map(|postings| (Arc::clone(name), postings))
            });
        // Past the window budget no plan is complete: remember that outcome among the
        // recent filters, under this generation and view, rather than caching a partial plan.
        let Some((slots, arrivals, all_known)) =
            self.gather_arrivals(books, view, usize::MAX, cancel)?
        else {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .at(generation)
                .plans()
                .put(key, None);
            self.keep_plan(plan_key(Some(filters)), None);
            return Ok(None);
        };

        // An arrival some admitted book's live records reach is scanned already; the vectors
        // of the others are weighed besides the scan.
        let mut unreached: Vec<SlotRef> = slots.into_values().flatten().collect();
        if !unreached.is_empty() {
            let admitted_names: HashSet<&str> = admitted.iter().map(|name| name.as_ref()).collect();
            let reached = view.reached(&unreached, &|book| admitted_names.contains(book));
            unreached.retain(|slot| !reached.contains(&slot.key));
        }
        unreached.sort_unstable();
        unreached.dedup();
        if !unreached.is_empty() {
            log::info!(
                "{} vector(s) of texts that the {} book(s) a filter admits hold, recorded in \
                 none of them, are weighed besides the scan of those books",
                unreached.len(),
                admitted.len()
            );
        }
        let plan = Arc::new(ScanPlan {
            books: Some(admitted.iter().map(|name| name.as_ref()).collect()),
            arrivals,
            unreached,
            set_generation: view.generation(),
        });
        if all_known {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .at(generation)
                .plans()
                .put(key, Some(Arc::clone(&plan)));
        }
        self.keep_plan(plan_key(Some(filters)), Some(Arc::clone(&plan)));
        Ok(Some(plan))
    }

    /// The plan of an unfiltered search: every book's arrivals, nothing unreached. `None`,
    /// kept for the generation, when it cannot be made or would be too large.
    fn plan_library(
        &mut self,
        view: &SetView,
        cancel: &CancellationToken,
    ) -> Result<Option<Arc<ScanPlan>>, ResolveError> {
        let generation = self.generation_id();
        let kept = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(generation)
            .library
            .as_ref()
            .filter(|(id, _)| *id == view.id())
            .map(|(_, plan)| plan.clone());
        let plan = match kept {
            Some(plan) => plan,
            None => {
                let (plan, all_known) = match self.build_library_plan(view, cancel) {
                    Err(ResolveError::Cancelled) => return Err(ResolveError::Cancelled),
                    Err(error) => {
                        log::warn!("unfiltered semantic searches go unplanned: {error}");
                        (None, true)
                    }
                    Ok(plan) => plan,
                };
                if all_known {
                    self.cache
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .at(generation)
                        .library = Some((view.id(), plan.clone()));
                }
                plan
            }
        };
        self.keep_plan(plan_key(None), plan.clone());
        Ok(plan)
    }

    fn build_library_plan(
        &self,
        view: &SetView,
        cancel: &CancellationToken,
    ) -> Result<(Option<Arc<ScanPlan>>, bool), ResolveError> {
        #[cfg(test)]
        if FAIL_PLANS.with(std::cell::Cell::get) {
            return Err(index_error("a test made planning fail"));
        }
        #[cfg(test)]
        let cap = LIBRARY_CAP.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let cap = LIBRARY_ARRIVALS;
        let books = self.library_postings()?;
        let Some((_, arrivals, all_known)) =
            self.gather_arrivals(books.into_par_iter().map(Ok), view, cap, cancel)?
        else {
            log::warn!(
                "more than {cap} texts arrived in books since the vector set was built; \
                 unfiltered semantic searches go unplanned until it is updated"
            );
            return Ok((None, true));
        };
        Ok((
            Some(Arc::new(ScanPlan {
                books: None,
                arrivals,
                unreached: Vec::new(),
                set_generation: view.generation(),
            })),
            all_known,
        ))
    }

    /// Every book with a `filePath` term in the index, in name order, with its postings:
    /// each segment's term dictionary read once.
    fn library_postings(&self) -> Result<Vec<(Arc<str>, Postings)>, ResolveError> {
        let mut books: BTreeMap<Arc<str>, Postings> = BTreeMap::new();
        for reader in self.searcher.segment_readers() {
            let inverted = reader.inverted_index(self.file_path).map_err(index_error)?;
            let mut terms = inverted.terms().stream().map_err(index_error)?;
            while terms.advance() {
                let Ok(name) = std::str::from_utf8(terms.key()) else {
                    continue;
                };
                let posting = (reader.segment_id(), reader.num_deleted_docs());
                match books.get_mut(name) {
                    Some(postings) => postings.push(posting),
                    None => {
                        books.insert(Arc::from(name), vec![posting]);
                    }
                }
            }
        }
        Ok(books
            .into_iter()
            .map(|(name, mut postings)| {
                postings.sort_unstable();
                (name, postings)
            })
            .collect())
    }

    /// `book`'s postings: the segments whose term dictionary holds it.
    fn postings(&self, book: &str) -> Result<Postings, ResolveError> {
        let term = Term::from_field_text(self.file_path, book);
        let mut postings: Postings = Vec::new();
        for reader in self.searcher.segment_readers() {
            let inverted = reader.inverted_index(self.file_path).map_err(index_error)?;
            if inverted
                .get_term_info(&term)
                .map_err(index_error)?
                .is_some()
            {
                postings.push((reader.segment_id(), reader.num_deleted_docs()));
            }
        }
        // By segment, whatever order a searcher lists them in.
        postings.sort_unstable();
        Ok(postings)
    }

    /// The arrivals of `books`, given with their postings: by column value, the live slots
    /// of each text's vector, and the books it arrived in, in name order, with their first
    /// line of it. Those the view does not know are looked up in the set in one pass.
    /// `None` past `cap` arrivals.
    fn gather_arrivals(
        &self,
        books: impl ParallelIterator<Item = Result<(Arc<str>, Postings), ResolveError>>,
        view: &SetView,
        cap: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<Gathered>, ResolveError> {
        #[cfg(test)]
        let window_limit = WINDOW_ARRIVAL_CAP.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let window_limit = LIBRARY_ARRIVALS;
        let window_budget = std::sync::atomic::AtomicUsize::new(0);
        let read = on_semantic_pool(|| {
            books
                .map(|book| {
                    if cancel.is_cancelled() {
                        return Err(ResolveError::Cancelled);
                    }
                    if window_budget.load(std::sync::atomic::Ordering::Relaxed) > window_limit {
                        return Ok(None);
                    }
                    let (name, postings) = book?;
                    let arrivals =
                        self.arrivals(&name, postings, view, window_limit, &window_budget, cancel)?;
                    Ok(match arrivals {
                        BookArrivals::TooManyWindowOccurrences => None,
                        arrivals => Some((name, arrivals)),
                    })
                })
                // Both None (overflow) and Err stop Rayon, dropping every partial result.
                .collect::<Result<Option<Vec<_>>, ResolveError>>()
        });
        // Cancellation wins even if a different worker reported overflow first. It must
        // never become a cached backoff for this filter or for the whole library.
        if cancel.is_cancelled() {
            return Err(ResolveError::Cancelled);
        }
        let Some(read) = read? else {
            log::warn!(
                "more than {window_limit} changed-book window occurrences need \
                 discovery; searches go unplanned until the vector set is updated"
            );
            return Ok(None);
        };
        let mut known: Vec<(Arc<str>, Arc<[Arrival]>)> = Vec::new();
        let mut unknown: Vec<(Arc<str>, Unread)> = Vec::new();
        for (name, read) in read {
            match read {
                BookArrivals::TooManyWindowOccurrences => return Ok(None),
                BookArrivals::Known(arrivals) => known.push((name, arrivals)),
                BookArrivals::Read(unread) if !unread.values.is_empty() => {
                    unknown.push((name, unread));
                }
                BookArrivals::Read(_) => {}
            }
        }
        let mut count: usize = known.iter().map(|(_, arrivals)| arrivals.len()).sum();
        if count > cap {
            return Ok(None);
        }
        // Whether every "alone" answer the plan rests on was known: one that is not is for
        // this call only, so the plan made from it is not kept for the generation.
        let mut all_known = true;
        if !unknown.is_empty() {
            #[cfg(test)]
            {
                if CANCEL_LOOKUPS.with(std::cell::Cell::get) {
                    return Err(ResolveError::Cancelled);
                }
                self.cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .at(self.generation_id())
                    .lookups += 1;
            }
            // A text the set holds no live vector of is nothing to look for.
            let wanted: HashSet<u64> = unknown
                .iter()
                .flat_map(|(_, unread)| unread.values.iter().map(|(value, _)| *value))
                .collect();
            let mut held = on_semantic_pool(|| view.live_slots(&wanted, cancel))
                .ok_or(ResolveError::Cancelled)?;
            // A short line that shares a neighbour's vector has no slot of its own: it arrives
            // with the vector it shares.
            let slotted: HashSet<u64> = held.iter().map(|slot| slot.key.column_value()).collect();
            let unslotted: HashSet<u64> = wanted.difference(&slotted).copied().collect();
            let mut shared: HashMap<u64, Vec<u64>> = HashMap::new();
            if !unslotted.is_empty() {
                let targets = view
                    .alias_targets(&unslotted, cancel)
                    .ok_or(ResolveError::Cancelled)?;
                let values: HashSet<u64> = targets
                    .iter()
                    .map(|(_, target)| target.column_value())
                    .filter(|value| !slotted.contains(value))
                    .collect();
                if !values.is_empty() {
                    held.extend(
                        on_semantic_pool(|| view.live_slots(&values, cancel))
                            .ok_or(ResolveError::Cancelled)?,
                    );
                }
                for (anchor, target) in targets {
                    shared
                        .entry(anchor)
                        .or_default()
                        .push(target.column_value());
                }
            }
            held.sort_unstable_by_key(|slot| (slot.key.column_value(), slot.seg, slot.slot));
            held.dedup();
            let slots_of = |value: u64| {
                let at = held.partition_point(|slot| slot.key.column_value() < value);
                held[at..]
                    .iter()
                    .take_while(move |slot| slot.key.column_value() == value)
            };
            for (name, unread) in unknown {
                let mut found: Vec<Arrival> = unread
                    .values
                    .iter()
                    .flat_map(|&(value, ordinal)| {
                        let targets = shared.get(&value).map_or(&[][..], Vec::as_slice);
                        std::iter::once(value)
                            .chain(targets.iter().copied())
                            .flat_map(&slots_of)
                            .map(move |slot| Arrival {
                                slot: *slot,
                                ordinal,
                            })
                    })
                    .collect();
                let known_alone = self.drop_alone_short(&name, &mut found, cancel)?;
                all_known &= known_alone;
                found.sort_unstable();
                let found: Arc<[Arrival]> = found.into();
                if known_alone {
                    view.remember_arrivals(
                        Arc::clone(&name),
                        unread.postings,
                        unread.text_hash,
                        Known::Arrivals(Arc::clone(&found)),
                    );
                }
                count += found.len();
                known.push((name, found));
            }
        }
        // Remembered past the cap too, so the next generation stops at the count above.
        if count > cap {
            return Ok(None);
        }
        let mut slots: HashMap<u64, Vec<SlotRef>> = HashMap::new();
        let mut arrivals: PlanArrivals = HashMap::new();
        for (name, found) in &known {
            for arrival in found.iter() {
                let value = arrival.slot.key.column_value();
                slots.entry(value).or_default().push(arrival.slot);
                arrivals
                    .entry(value)
                    .or_default()
                    .push((Arc::clone(name), arrival.ordinal));
            }
        }
        // Keep distinct source ordinals, including windows beneath different parents.
        for books in arrivals.values_mut() {
            books.sort_by(|a, b| a.0.cmp(&b.0));
            books.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        }
        Ok(Some((slots, arrivals, all_known)))
    }

    /// Drops from `found`, the texts the set holds that arrived in `book`, each held by a line
    /// keyed from its own short text alone: that text is the same in every book that holds
    /// it, not one that arrived here ([`crate::semantic_keys::keyed_alone_short`]). Asked only
    /// of what the set holds, so a book that shares nothing with the set reads nothing.
    /// `false` when a line could not be read now: it is kept in `found`, and what is left is
    /// an answer for this call only, not one to remember.
    fn drop_alone_short(
        &self,
        book: &str,
        found: &mut Vec<Arrival>,
        cancel: &CancellationToken,
    ) -> Result<bool, ResolveError> {
        if found.is_empty() {
            return Ok(true);
        }
        let Some(lines) = self.book(book)? else {
            return Ok(true);
        };
        let mut positions: Vec<usize> = found
            .iter()
            .filter_map(|arrival| lines.position(arrival.ordinal))
            .filter(|&position| !self.beside_keyed(lines.docs[position]))
            .collect();
        positions.sort_unstable();
        positions.dedup();
        let mut alone: HashSet<u32> = HashSet::new();
        let mut known = true;
        for batch in positions.chunks(1024) {
            if cancel.is_cancelled() {
                return Err(ResolveError::Cancelled);
            }
            for (&position, answer) in batch.iter().zip(self.keyed_alone_short(&lines, batch)?) {
                match answer {
                    Some(true) => {
                        alone.insert(lines.ordinals[position]);
                    }
                    Some(false) => {}
                    None => known = false,
                }
            }
        }
        found.retain(|arrival| !alone.contains(&arrival.ordinal));
        Ok(known)
    }

    /// `book`'s arrivals, when the view knows them for the book's postings — which reads
    /// none of its lines — or for its text; otherwise the texts its live lines hold that no
    /// live record of the set places in it, by column value, sorted, with what they were
    /// read from. One pass over the book's postings reads its text hash and its column.
    fn arrivals(
        &self,
        book: &Arc<str>,
        postings: Postings,
        view: &SetView,
        window_limit: usize,
        window_budget: &std::sync::atomic::AtomicUsize,
        cancel: &CancellationToken,
    ) -> Result<BookArrivals, ResolveError> {
        let overflowed = || window_budget.load(std::sync::atomic::Ordering::Relaxed) > window_limit;
        if cancel.is_cancelled() {
            return Err(ResolveError::Cancelled);
        }
        if overflowed() {
            return Ok(BookArrivals::TooManyWindowOccurrences);
        }
        let term = Term::from_field_text(self.file_path, book);
        if let Some((text_hash, known)) = view.known_arrivals(book, &postings) {
            return Ok(BookArrivals::of(known, postings, text_hash));
        }
        #[cfg(test)]
        {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .at(self.generation_id())
                .walks += 1;
        }
        let mut text_hash: Option<u64> = None;
        let mut one_text = true;
        // `(value, ordinal)` of every keyed live line.
        let mut live: Vec<(u64, u32)> = Vec::new();
        for (segment_ord, reader) in self.searcher.segment_readers().iter().enumerate() {
            let inverted = reader.inverted_index(self.file_path).map_err(index_error)?;
            let Some(mut postings) = inverted
                .read_postings(&term, IndexRecordOption::Basic)
                .map_err(index_error)?
            else {
                continue;
            };
            let columns = &self.columns[segment_ord];
            let mut doc = postings.doc();
            let mut checked = 0usize;
            while doc != TERMINATED {
                if checked.is_multiple_of(4096) {
                    if cancel.is_cancelled() {
                        return Err(ResolveError::Cancelled);
                    }
                    if overflowed() {
                        return Ok(BookArrivals::TooManyWindowOccurrences);
                    }
                }
                checked += 1;
                if !reader.is_deleted(doc) {
                    // Only the document `stamp_book_fingerprints` wrote holds the book's hash.
                    if let Some(hash) = columns.text_hash.first(doc) {
                        one_text &= *text_hash.get_or_insert(hash) == hash;
                    }
                    let value = columns.chunk_key.as_ref().and_then(|keys| keys.first(doc));
                    if let (Some(value), Some(id)) = (value, columns.id.first(doc)) {
                        if value != 0 {
                            // Ids compose `bookNumber << 32` and `ordinal + 1`.
                            live.push((value, (id & 0xFFFF_FFFF).saturating_sub(1) as u32));
                        }
                    }
                }
                doc = postings.advance();
            }
        }
        // Lines of two texts of the book — a reindex cut short — have no hash to keep by.
        let text_hash = text_hash.filter(|_| one_text).unwrap_or(0);
        if let Some(known) = view.known_arrivals_of_text(book, text_hash, &postings) {
            return Ok(BookArrivals::of(known, postings, text_hash));
        }
        // Each value once, at the first line that holds it.
        live.sort_unstable();
        live.dedup_by_key(|(value, _)| *value);
        let mut records = Vec::new();
        view.recorded(book, &mut records);
        let mut recorded: Vec<u64> = records.iter().map(|(key, _)| key.column_value()).collect();
        recorded.sort_unstable();
        let mut values: Vec<(u64, u32)> = live
            .into_iter()
            .filter(|(value, _)| recorded.binary_search(value).is_err())
            .collect();
        // A parent anchor can already be recorded while the rest of its line changes,
        // bringing in windows recorded only in another book (or under another parent).
        // The published full-book hash makes unchanged books cheap; only changed or
        // unknown windowed books read their text, once for this hash and set generation.
        if view.has_windows() && (text_hash == 0 || view.book_source_hash(book) != Some(text_hash))
        {
            if overflowed() {
                return Ok(BookArrivals::TooManyWindowOccurrences);
            }
            if let Some(lines) = self.book(book)? {
                for start in (0..lines.docs.len()).step_by(1024) {
                    if cancel.is_cancelled() {
                        return Err(ResolveError::Cancelled);
                    }
                    if overflowed() {
                        return Ok(BookArrivals::TooManyWindowOccurrences);
                    }
                    let end = (start + 1024).min(lines.docs.len());
                    let windows = recompute_window_keys_at_with(
                        &self.searcher,
                        &lines.docs[start..end],
                        &self.chunker,
                    )
                    .map_err(index_error)?;
                    if overflowed() {
                        return Ok(BookArrivals::TooManyWindowOccurrences);
                    }
                    for (offset, keys) in windows.into_iter().enumerate() {
                        let position = start + offset;
                        let keys = keys.ok_or_else(|| index_error(format!(
                            "the text of {book:?} line {} cannot be read while discovering semantic windows",
                            lines.ordinals[position]
                        )))?;
                        // Preserve every source ordinal: a repeated window under a
                        // different parent is a new occurrence even within one book.
                        for (_, key) in keys.iter() {
                            if window_budget.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                >= window_limit
                            {
                                #[cfg(test)]
                                if CANCEL_ON_WINDOW_OVERFLOW.with(std::cell::Cell::get) {
                                    cancel.cancel();
                                }
                                return Ok(BookArrivals::TooManyWindowOccurrences);
                            }
                            values.push((key.column_value(), lines.ordinals[position]));
                        }
                    }
                }
            }
        }
        values.sort_unstable();
        values.dedup();
        let values: Arc<[(u64, u32)]> = values.into();
        // Remembered now, so that a plan cancelled before the set is asked keeps this walk.
        let known = if values.is_empty() {
            Known::Arrivals(Arc::from([]))
        } else {
            Known::Unlooked(Arc::clone(&values))
        };
        view.remember_arrivals(Arc::clone(book), postings.clone(), text_hash, known);
        Ok(BookArrivals::Read(Unread {
            postings,
            text_hash,
            values,
        }))
    }
}

/// By column value, the books a text arrived in, each with its first line of it.
type PlanArrivals = HashMap<u64, Vec<(Arc<str>, u32)>>;

/// By column value, the live slots of each arrival's vector, and its books; and whether
/// every "alone" answer they rest on was known, so the plan made from them may be kept.
type Gathered = (HashMap<u64, Vec<SlotRef>>, PlanArrivals, bool);

/// A book's arrivals as [`LiveResolver::arrivals`] finds them.
enum BookArrivals {
    /// Changed-book window discovery exceeded its bounded working set. No partial plan
    /// is cached or returned: both filtered and unfiltered planning back off.
    TooManyWindowOccurrences,
    /// Known to the view: the live slots of their vectors, and their lines.
    Known(Arc<[Arrival]>),
    /// Not yet looked up in the set.
    Read(Unread),
}

impl BookArrivals {
    fn of(known: Known, postings: Postings, text_hash: u64) -> Self {
        match known {
            Known::Arrivals(arrivals) => Self::Known(arrivals),
            Known::Unlooked(values) => Self::Read(Unread {
                postings,
                text_hash,
                values,
            }),
        }
    }
}

/// A book's arrivals as read from its lines, before the set is asked about them.
struct Unread {
    /// What they were read from.
    postings: Postings,
    text_hash: u64,
    /// Their column values, sorted, each with the first line of the book that holds it.
    values: Arc<[(u64, u32)]>,
}

/// The live index as compaction asks it: the key each live line of a book holds now, from
/// the column. Compaction re-anchors a record on the nearest live line that holds its key,
/// and prunes one whose book no longer holds it.
pub(crate) struct LiveKeys<'a> {
    resolver: &'a LiveResolver<'a>,
    /// The library version the index holds, which the caller knows and the index does not.
    library_version: u32,
}

impl<'a> LiveKeys<'a> {
    /// The live index as compaction asks it, or `None` without the column: recomputing every
    /// book's keys would read the whole store, and keys this cannot give would prune every
    /// record as stale.
    pub(crate) fn new(resolver: &'a LiveResolver<'a>, library_version: u32) -> Option<Self> {
        resolver.has_column().then_some(Self {
            resolver,
            library_version,
        })
    }
}

impl LiveKeySource for LiveKeys<'_> {
    fn library_version(&self) -> u32 {
        self.library_version
    }

    fn resolve_record(
        &self,
        key: ChunkKey,
        record: &RecordRef,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<RecordRef>>, ResolveError> {
        let Some(book) = self.resolver.book(&record.book)? else {
            return Ok(None);
        };
        let found =
            self.resolver
                .search_record(&book, key, record, usize::MAX, &HashSet::new(), cancel)?;
        found
            .into_iter()
            .map(|(position, window)| {
                // At the set's width, so a re-anchored record dedups with the ones kept.
                let anchor = self.resolver.key_at(&book, position)?;
                Ok(RecordRef {
                    book: Arc::clone(&record.book),
                    hint: book.ordinals[position],
                    window,
                    anchor: anchor.map(|anchor| {
                        if key.is_narrow() {
                            anchor.narrowed()
                        } else {
                            anchor
                        }
                    }),
                })
            })
            .collect::<Result<Vec<_>, ResolveError>>()
            .map(Some)
    }

    fn book_keys(&self, book: &str, out: &mut Vec<(u32, u64)>) -> Result<bool, ResolveError> {
        self.resolver.lock_keys().clear();
        self.resolver.lock_windows().clear();
        self.resolver
            .rejected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.resolver
            .recomputed_anchors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        out.clear();
        let Some(lines) = self.resolver.book(book)? else {
            return Ok(false);
        };
        out.extend(
            lines
                .ordinals
                .iter()
                .zip(&lines.docs)
                .map(|(&ordinal, &address)| {
                    (ordinal, self.resolver.column_value(address).unwrap_or(0))
                }),
        );
        Ok(true)
    }
}

/// An alias record as the first-window record of the short line it names: its own key, the
/// anchor, at its hint. `None` for any other record, and for an alias without its anchor.
fn alias_line(record: &RecordRef) -> Option<(ChunkKey, RecordRef)> {
    let anchor = record.anchor.filter(|_| record.window == ALIAS_WINDOW)?;
    Some((
        anchor,
        RecordRef {
            window: 0,
            ..record.clone()
        },
    ))
}

/// How far a short line's owner, the neighbour whose vector it shares, may be from it.
const ALIAS_REACH: u64 = 2;

/// Leaves out each alias row whose owner — a first-window row of the same hit and book, at
/// most [`ALIAS_REACH`] lines away — is a row too: it would only repeat the owner's match.
/// Returns the lines left out, by book and id.
fn drop_listed_owners_aliases(lines: &mut Vec<ResolvedLine>) -> Vec<(String, u64)> {
    if !lines.iter().any(|line| line.window == ALIAS_WINDOW) {
        return Vec::new();
    }
    let owners: HashSet<(u32, &str, u64)> = lines
        .iter()
        .filter(|line| line.window == 0)
        .map(|line| (line.hit, line.file_path.as_str(), line.segment))
        .collect();
    let keep: Vec<bool> = lines
        .iter()
        .map(|line| {
            line.window != ALIAS_WINDOW
                || !(1..=ALIAS_REACH).any(|distance| {
                    [
                        line.segment.checked_sub(distance),
                        line.segment.checked_add(distance),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|segment| owners.contains(&(line.hit, line.file_path.as_str(), segment)))
                })
        })
        .collect();
    let dropped = lines
        .iter()
        .zip(&keep)
        .filter(|(_, keep)| !**keep)
        .map(|(line, _)| (line.file_path.clone(), line.line_id))
        .collect();
    let mut keep = keep.into_iter();
    lines.retain(|_| keep.next().unwrap_or(true));
    dropped
}

/// Whether `compiled` filters admit a book, by the sidecar's own book test: every book
/// without any.
fn admits(compiled: Option<&CompiledFilters<'_>>, name: &str, info: &BookInfo) -> bool {
    compiled.is_none_or(|compiled| compiled.matches_book(name, &info.facets, info.is_pdf))
}

impl CandidateResolver for LiveResolver<'_> {
    /// The index's generation, with the top bit set for a planned search: one that could not
    /// be planned answers without its arrivals, and the query cache must not hand that answer
    /// to one that was. The library database a line's text is read from is folded in: a new
    /// database, a commit to it without suspension, or one that cannot be read now, is
    /// another answer.
    fn generation(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let library = crate::line_source::query_cache_generation();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (self.generation_id(), library).hash(&mut hasher);
        let generation = hasher.finish() & !(1 << 63);
        if !self.plans.is_empty() || !self.range_plans.is_empty() {
            generation | 1 << 63
        } else {
            generation
        }
    }

    fn selected_slots(
        &self,
        filters: Option<&SearchFilters>,
        set_generation: u64,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<otzaria_semantic_search::semantic::resolve::SelectedSlot>>, ResolveError>
    {
        self.selected_range_slots(filters, set_generation, cancel)
    }

    fn admissible_books(
        &self,
        filters: Option<&SearchFilters>,
    ) -> Result<Option<BookSet>, ResolveError> {
        #[cfg(test)]
        if FAIL_SCANS.with(std::cell::Cell::get) {
            return Err(index_error("a test made the scan fail"));
        }
        let Some(compiled) = filters.and_then(SearchFilters::compile) else {
            return Ok(None);
        };
        // A planned search scans the books its plan admitted.
        if let Some(books) = self.plan_for(filters).and_then(|plan| plan.books.as_ref()) {
            return Ok(Some(books.clone()));
        }
        let directory = self.directory()?;
        Ok(Some(
            directory
                .books
                .iter()
                .filter(|(name, info)| compiled.matches_book(name, &info.facets, info.is_pdf))
                .map(|(name, _)| name.to_string())
                .collect(),
        ))
    }

    /// The vectors of the texts that moved into the admitted books and that no admitted
    /// book's live records reach, as the plan found them, when the set the sidecar scans is
    /// the generation the plan was made for; none otherwise. Each comes back as a hit whose
    /// records name only books the filter does not admit, and is resolved in the admitted
    /// books it arrived in alone.
    fn unreached(
        &self,
        filters: Option<&SearchFilters>,
        set_generation: u64,
        _cancel: &CancellationToken,
    ) -> Result<Vec<SlotRef>, ResolveError> {
        Ok(match self.plan_for(filters) {
            Some(plan) if plan.set_generation == set_generation => plan.unreached.clone(),
            _ => Vec::new(),
        })
    }

    fn resolve(
        &self,
        hits: &[VectorHit],
        filters: Option<&SearchFilters>,
        cancel: &CancellationToken,
    ) -> Result<Vec<ResolvedLine>, ResolveError> {
        if ranges::active(filters) {
            let lines = self.resolve_ranges(hits, filters, cancel)?;
            return Ok(self.finish_resolved_lines(hits, lines));
        }
        let mut lines = Vec::new();
        // Deduplicate within each hit; compare adjusted occurrence scores at the end.
        let mut taken: HashSet<DocAddress> = HashSet::new();
        let mut unresolved: Vec<usize> = Vec::new();
        let mut moved_windows: Vec<usize> = Vec::new();
        let compiled = filters.and_then(SearchFilters::compile);
        // Under a filter a record's book is admitted or not by the directory, before its
        // lines are read: a vector weighed besides the scan — a text that moved into an
        // admitted book — has records only in books the filter does not admit, and is
        // resolved in the admitted books it arrived in alone.
        let directory = match compiled {
            Some(_) => Some(self.directory()?),
            None => None,
        };
        let admitted = |name: &str| match (&compiled, &directory) {
            (Some(compiled), Some(directory)) => directory
                .books
                .get(name)
                .is_some_and(|info| compiled.matches_book(name, &info.facets, info.is_pdf)),
            _ => true,
        };
        self.prefetch(hits, admitted, cancel);
        for (hit_index, hit) in hits.iter().enumerate() {
            taken.clear();
            if cancel.is_cancelled() {
                return Err(ResolveError::Cancelled);
            }
            // Two passes, so that the cap goes to every book before it goes to any book's
            // second line: first one line for each record — at its hint, or, for a record
            // whose line moved, the nearest line of its book that holds the key — and one
            // for each admitted book the text arrived in under a plan; then, in that order,
            // the other lines of those books that hold it, which the set records once per
            // book, with what is left of the cap.
            let mut emitted = 0usize;
            let mut found: Vec<(Arc<BookLines>, usize, u8)> = Vec::new();
            let mut missed: Vec<(Arc<BookLines>, RecordRef)> = Vec::new();
            for record in &hit.records {
                if emitted == MAX_LINES_PER_HIT {
                    break;
                }
                if let (Some(compiled), Some(directory)) = (&compiled, &directory) {
                    let admitted = directory
                        .books
                        .get(record.book.as_ref())
                        .is_some_and(|info| {
                            compiled.matches_book(&record.book, &info.facets, info.is_pdf)
                        });
                    if !admitted {
                        continue;
                    }
                }
                let Some(book) = self.book(&record.book)? else {
                    continue;
                };
                if !admits(compiled.as_ref(), &book.name, &book.info) {
                    continue;
                }
                let Some((position, window)) = book
                    .position(record.hint)
                    .map(|position| {
                        self.record_at(&book, position, hit.key, record)
                            .map(|window| window.map(|window| (position, window)))
                    })
                    .transpose()?
                    .flatten()
                else {
                    missed.push((book, record.clone()));
                    continue;
                };
                if !taken.insert(book.docs[position]) {
                    continue;
                }
                lines.push(self.describe(hit_index, &book, position, window)?);
                emitted += 1;
                found.push((book, position, window));
            }
            // A record whose line moved is looked for in its book — once per book with the
            // column, which reads every line of it; around each such hint without, or for a window.
            let mut searched: HashSet<&str> = HashSet::new();
            for (book, record) in &missed {
                if emitted == MAX_LINES_PER_HIT {
                    break;
                }
                if self.column && record.window == 0 && !searched.insert(&book.name) {
                    continue;
                }
                if let Some(&(position, window)) = self
                    .search_record(book, hit.key, record, 1, &taken, cancel)?
                    .first()
                {
                    taken.insert(book.docs[position]);
                    lines.push(self.describe(hit_index, book, position, window)?);
                    emitted += 1;
                    found.push((Arc::clone(book), position, window));
                }
            }
            // Under a plan, the admitted books the text arrived in since the set was built,
            // which the set does not record it in: the first line of each that holds it,
            // looked for first where the plan found it.
            if let Some(arrived) = self
                .plan_for(filters)
                .and_then(|plan| plan.arrivals.get(&hit.key.column_value()))
            {
                for (name, ordinal) in arrived {
                    if emitted == MAX_LINES_PER_HIT {
                        break;
                    }
                    let Some(book) = self.book(name)? else {
                        continue;
                    };
                    let mut place = self.at_hint(&book, hit.key, 0, *ordinal)?;
                    if place.is_none() {
                        place = self.at_hint(&book, hit.key, 1, *ordinal)?;
                    }
                    // A short line arrived through its alias: that alias first, before a record
                    // of the hit's own text in another book could take the line next to it.
                    let held = book
                        .position(*ordinal)
                        .and_then(|position| self.column_value(book.docs[position]));
                    let (aliases, others): (Vec<&RecordRef>, Vec<&RecordRef>) =
                        hit.records.iter().partition(|record| {
                            record.window == ALIAS_WINDOW
                                && record
                                    .anchor
                                    .is_some_and(|anchor| Some(anchor.column_value()) == held)
                        });
                    for record in aliases.into_iter().chain(others) {
                        if place.is_some() {
                            break;
                        }
                        let mut arrived_record = record.clone();
                        arrived_record.hint = *ordinal;
                        if let Some(&found) = self
                            .search_record(&book, hit.key, &arrived_record, 1, &taken, cancel)?
                            .first()
                        {
                            place = Some(found);
                            break;
                        }
                    }
                    if let Some((position, window)) = place {
                        if !taken.insert(book.docs[position]) {
                            continue;
                        }
                        lines.push(self.describe(hit_index, &book, position, window)?);
                        emitted += 1;
                        found.push((book, position, window));
                    }
                }
            }
            // Then each book's other lines of the text, in the order its first was found.
            // The candidates each book put off come after every book's others, so that one
            // book's cannot spend the budget another's likelier ones need.
            let mut budget = MAX_FAILED_REPEATS;
            let mut room = MAX_LINES_PER_HIT - emitted;
            let mut repeats: Vec<(Vec<usize>, Vec<usize>)> = Vec::new();
            for (book, position, window) in &found {
                if room == 0 {
                    break;
                }
                // A short line may have no lineHash in legacy indexes. Find its
                // repeats by its own first-window key, using the cached anchor index
                // (recomputed from text without the chunkKey column).
                if *window == ALIAS_WINDOW {
                    let held = if let Some(anchor) = self.key_at(book, *position)? {
                        self.search_record(
                            book,
                            anchor,
                            &RecordRef {
                                book: Arc::clone(&book.name),
                                hint: book.ordinals[*position],
                                window: 0,
                                anchor: Some(anchor),
                            },
                            room,
                            &taken,
                            cancel,
                        )?
                        .into_iter()
                        .map(|(position, _)| position)
                        .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    };
                    taken.extend(held.iter().map(|&other| book.docs[other]));
                    room -= held.len();
                    repeats.push((held, Vec::new()));
                    continue;
                }
                let (held, later) =
                    self.repeats_of(book, *position, hit.key, *window, room, &taken, &mut budget)?;
                taken.extend(held.iter().map(|&other| book.docs[other]));
                room -= held.len();
                repeats.push((held, later));
            }
            for ((book, _, _), (held, later)) in found.iter().zip(&mut repeats) {
                if room == 0 {
                    break;
                }
                let more = self.put_off_repeats(book, later, hit.key, room, &taken, &mut budget)?;
                taken.extend(more.iter().map(|&other| book.docs[other]));
                room -= more.len();
                held.extend(more);
            }
            for ((book, _, window), (mut held, _)) in found.iter().zip(repeats) {
                held.sort_unstable();
                for other in held {
                    // A repeat holds the line's text, and with it the same windows.
                    let window = match *window {
                        0 => 0,
                        ALIAS_WINDOW => ALIAS_WINDOW,
                        _ => self.window_of(book, other, hit.key)?.unwrap_or(*window),
                    };
                    lines.push(self.describe(hit_index, book, other, window)?);
                    emitted += 1;
                }
            }
            #[cfg(test)]
            {
                let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
                let cache = cache.at(self.generation_id());
                cache.worst_failures = cache.worst_failures.max(MAX_FAILED_REPEATS - budget);
            }
            // No column holds a key past a line's first window, so a pass over them could not
            // find one: such a hit stays unresolved.
            if emitted == 0 && !hit.records.is_empty() {
                if hit
                    .records
                    .iter()
                    .any(|record| record.window > 0 && record.anchor.is_some())
                {
                    moved_windows.push(hit_index);
                }
                if hit.records.iter().any(|record| record.window == 0) {
                    unresolved.push(hit_index);
                }
            }
        }

        // The text moved to another book, or left every book it was in: one pass over the
        // whole column for every such hit together, and only with a column to pass over. A
        // filtered plan needs none: every admitted book a text is in now either records it
        // or has it among its arrivals. Where the pass found a value is kept for the
        // generation, found or not, so it is passed for at most once.
        let filtered_plan = self
            .plan_for(filters)
            .is_some_and(|plan| plan.books.is_some());
        if self.column && !filtered_plan && !unresolved.is_empty() {
            let generation = self.generation_id();
            let mut found: HashMap<u64, Arc<[DocAddress]>> = HashMap::new();
            let wanted: HashSet<u64> = {
                let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
                let moved = cache.at(generation).moved();
                let mut wanted = HashSet::new();
                for &hit in &unresolved {
                    let value = hits[hit].key.column_value();
                    if value == 0 || found.contains_key(&value) {
                        continue;
                    }
                    match moved.get(&value) {
                        Some(places) => {
                            found.insert(value, Arc::clone(places));
                        }
                        None => {
                            wanted.insert(value);
                        }
                    }
                }
                wanted
            };
            if !wanted.is_empty() {
                #[cfg(test)]
                {
                    self.cache
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .at(generation)
                        .passes += 1;
                }
                let mut passed = self.find_everywhere(&wanted, cancel)?;
                let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
                let moved = cache.at(generation).moved();
                for value in wanted {
                    let places: Arc<[DocAddress]> =
                        passed.remove(&value).unwrap_or_default().into();
                    moved.put(value, Arc::clone(&places));
                    found.insert(value, places);
                }
            }
            for &hit_index in &unresolved {
                taken.clear();
                let key = hits[hit_index].key;
                let Some(places) = found.get(&key.column_value()) else {
                    continue;
                };
                // A short line's own text alone is found only in a book a record places it in
                // (`keyed_alone_short`).
                let elsewhere_alone = |book: &BookLines, position: usize| {
                    if hits[hit_index]
                        .records
                        .iter()
                        .any(|record| *record.book == *book.name)
                    {
                        return Ok(false);
                    }
                    Ok(self.keyed_alone_short(book, &[position])?[0] == Some(true))
                };
                // As for records: a line of each book, then the books' other lines, by book
                // and line, while the cap lasts. Each is held to the whole key.
                let mut emitted = 0usize;
                let mut books: HashSet<Arc<str>> = HashSet::new();
                let mut others: Vec<(Arc<BookLines>, usize)> = Vec::new();
                for &address in places.iter() {
                    if emitted == MAX_LINES_PER_HIT {
                        break;
                    }
                    if taken.contains(&address) {
                        continue;
                    }
                    let Some((book, position)) = self.locate(address)? else {
                        continue;
                    };
                    if !admits(compiled.as_ref(), &book.name, &book.info) {
                        continue;
                    }
                    if books.contains(&book.name) {
                        others.push((book, position));
                        continue;
                    }
                    if elsewhere_alone(&book, position)? {
                        continue;
                    }
                    if self.verified(&book, position, key)? {
                        taken.insert(address);
                        lines.push(self.describe(hit_index, &book, position, 0)?);
                        emitted += 1;
                        books.insert(Arc::clone(&book.name));
                    }
                }
                others.sort_by(|a, b| (&a.0.name, a.1).cmp(&(&b.0.name, b.1)));
                for (book, position) in others {
                    if emitted == MAX_LINES_PER_HIT {
                        break;
                    }
                    let address = book.docs[position];
                    if !taken.contains(&address)
                        && !elsewhere_alone(&book, position)?
                        && self.verified(&book, position, key)?
                    {
                        taken.insert(address);
                        lines.push(self.describe(hit_index, &book, position, 0)?);
                        emitted += 1;
                    }
                }
            }
        }
        if self.column && !moved_windows.is_empty() {
            let values: HashSet<u64> = moved_windows
                .iter()
                .flat_map(|&hit| hits[hit].records.iter())
                .filter(|record| record.window > 0)
                .filter_map(|record| record.anchor.map(|key| key.column_value()))
                .collect();
            let places = self.moved_places(&values, cancel)?;
            for hit_index in moved_windows {
                taken.clear();
                let hit = &hits[hit_index];
                let mut emitted = 0;
                for record in hit.records.iter().filter(|record| record.window > 0) {
                    let Some(anchor) = record.anchor else {
                        continue;
                    };
                    let Some(addresses) = places.get(&anchor.column_value()) else {
                        continue;
                    };
                    for &address in addresses.iter() {
                        if cancel.is_cancelled() {
                            return Err(ResolveError::Cancelled);
                        }
                        if emitted == MAX_LINES_PER_HIT {
                            break;
                        }
                        if taken.contains(&address) {
                            continue;
                        }
                        let Some((book, position)) = self.locate(address)? else {
                            continue;
                        };
                        if !admits(compiled.as_ref(), &book.name, &book.info) {
                            continue;
                        }
                        if let Some(window) = self.record_at(&book, position, hit.key, record)? {
                            taken.insert(address);
                            lines.push(self.describe(hit_index, &book, position, window)?);
                            emitted += 1;
                        }
                    }
                }
            }
        }
        Ok(self.finish_resolved_lines(hits, lines))
    }
}

impl LiveResolver<'_> {
    fn finish_resolved_lines(
        &self,
        hits: &[VectorHit],
        mut lines: Vec<ResolvedLine>,
    ) -> Vec<ResolvedLine> {
        // Occurrence penalties can change which hit is best for the same source line.
        let score = |line: &ResolvedLine| {
            let hit = &hits[line.hit as usize];
            hit.score + hit.applied_penalty
                - match line.window {
                    0 => 0.0,
                    ALIAS_WINDOW => self.alias_penalty,
                    _ => hit.window_penalty,
                }
        };
        // Before the line dedupe: a short line hidden here may still stand by another hit.
        let dropped = drop_listed_owners_aliases(&mut lines);
        lines.sort_by(|a, b| score(b).total_cmp(&score(a)));
        let mut seen = HashSet::new();
        lines.retain(|line| seen.insert((line.file_path.clone(), line.line_id)));
        let mut described = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        // A line left out keeps no record: a lexical hit on it would read the alias window.
        for key in dropped.iter().filter(|key| !seen.contains(*key)) {
            described.remove(key);
        }
        for line in &lines {
            if let Some(record) = described.get_mut(&(line.file_path.clone(), line.line_id)) {
                record.window = line.window;
            }
        }
        lines
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::search_engine::{live_chunk_key_field, SearchEngine, TextStorage};
    use crate::semantic_keys::recompute_chunk_keys;
    use otzaria_semantic_search::semantic::resolve::RecordRef;
    use tantivy::{Index, ReloadPolicy};

    /// Saturating the global pool must not block unrelated tests running in parallel.
    /// Re-run this one test in its own process, with a small, predictable global pool.
    pub(crate) fn in_pool_test_process() -> bool {
        const CHILD: &str = "OTZARIA_SEMANTIC_POOL_TEST";
        let thread = std::thread::current();
        let test = thread.name().expect("test harness thread");
        if std::env::var(CHILD).as_deref() == Ok(test) {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, test)
            .env("RAYON_NUM_THREADS", "2")
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// Run actual planning/resolution while both global workers are occupied. The timed
    /// wait releases them even when a regression sends work back to the global pool.
    pub(crate) fn with_global_pool_busy<R>(work: impl FnOnce() -> R) -> R {
        use std::sync::{Barrier, Condvar};
        use std::time::{Duration, Instant};

        struct Release(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for Release {
            fn drop(&mut self) {
                let (released, changed) = &*self.0;
                *released.lock().unwrap() = true;
                changed.notify_all();
            }
        }
        let workers = rayon::current_num_threads();
        let release = Release(Arc::new((Mutex::new(false), Condvar::new())));
        let started = Arc::new(Barrier::new(workers + 1));
        for _ in 0..workers {
            let (release, started) = (Arc::clone(&release.0), Arc::clone(&started));
            rayon::spawn(move || {
                started.wait();
                let (released, changed) = &*release;
                let guard = released.lock().unwrap();
                let _ = changed
                    .wait_timeout_while(guard, Duration::from_secs(10), |released| !*released)
                    .unwrap();
            });
        }
        started.wait();
        let clock = Instant::now();
        let result = work();
        let elapsed = clock.elapsed();
        drop(release);
        assert!(
            elapsed < Duration::from_secs(5),
            "semantic work waited {elapsed:?} for the global pool"
        );
        result
    }

    /// Successful plans and overflow backoffs must share one bound and refresh their LRU
    /// position on reuse, so changing filters cannot accumulate unbounded negative entries.
    #[test]
    fn filtered_plan_cache_bounds_both_outcomes_and_keeps_recent_filters() {
        let key = |n| PlanKey {
            view: 7,
            filters: format!("filter {n}"),
        };
        let mut cache = ResolverCache::default();
        for n in 0..PLAN_CACHE {
            cache.plans().put(key(n), None);
        }
        assert!(cache.plans().get(&key(0)).unwrap().is_none());
        let plan = Arc::new(ScanPlan {
            books: Some(BookSet::default()),
            arrivals: HashMap::new(),
            unreached: Vec::new(),
            set_generation: 7,
        });
        cache.plans().put(key(PLAN_CACHE), Some(Arc::clone(&plan)));
        assert_eq!(cache.plans().len(), PLAN_CACHE);
        assert!(
            cache.plans().peek(&key(1)).is_none(),
            "evict the least recently used backoff"
        );
        assert!(
            cache.plans().peek(&key(0)).unwrap().is_none(),
            "retain a reused backoff"
        );
        assert!(Arc::ptr_eq(
            cache
                .plans()
                .get(&key(PLAN_CACHE))
                .unwrap()
                .as_ref()
                .unwrap(),
            &plan
        ));
        for n in PLAN_CACHE + 1..4 * PLAN_CACHE {
            cache.plans().put(key(n), None);
            assert_eq!(cache.plans().len(), PLAN_CACHE);
        }
        assert!(
            cache.plans().peek(&key(PLAN_CACHE)).is_none(),
            "old successful plans also expire"
        );
    }

    #[test]
    fn filtered_plan_backoffs_follow_the_view_and_are_cleared_with_plans() {
        let key = |view| PlanKey {
            view,
            filters: "same filter".into(),
        };
        let mut cache = ResolverCache::default();
        cache.at(1).plans().put(key(7), None);
        assert!(
            cache.plans().get(&key(8)).is_none(),
            "another vector view must plan anew"
        );
        assert!(cache.plans().get(&key(7)).unwrap().is_none());
        cache.forget_plans();
        assert!(
            cache.plans().get(&key(7)).is_none(),
            "releasing the vector view releases backoffs"
        );
        cache.plans().put(key(7), None);
        assert!(
            cache.at(2).plans().get(&key(7)).is_none(),
            "another index generation must plan anew"
        );
    }

    /// F3: a text that left its book, now held 1,100 times by one book and once by one added
    /// later. Found by the pass over the column, each book gets its line before any repeat.
    #[test]
    fn the_pass_over_the_column_leaves_every_book_its_line() {
        let dir = tempfile::TempDir::new().unwrap();
        let passage = "שורה חוזרת ארוכה דיה לעמוד לבדה בלי הקשר";
        let (many, once) = ("/books/many.txt", "/books/once.txt");
        let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
        for (key, order, text) in [
            (many, 0, vec![passage; 1_100].join("\n")),
            (
                once,
                1,
                format!("שורה פותחת בספר היחיד ארוכה דיה\n{passage}"),
            ),
        ] {
            engine
                .add_text_book_placed(
                    "ספר".into(),
                    "/א".into(),
                    key.into(),
                    order,
                    0,
                    text,
                    None,
                    TextStorage::InIndex,
                    None,
                )
                .unwrap();
            engine.commit().unwrap();
        }

        let index = Index::open_in_dir(dir.path()).unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let chunk_key = live_chunk_key_field(&index.schema(), dir.path());
        assert!(chunk_key.is_some());
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), chunk_key, &cache).unwrap();
        let book = resolver.book(once).unwrap().unwrap();
        let key = recompute_chunk_keys(resolver.searcher(), &book.docs, 1..2).unwrap()[0].unwrap();
        // Recorded in a book the index no longer holds: no plan, so the pass finds it.
        let hit = VectorHit {
            score: 1.0,
            window_penalty: 0.04,
            applied_penalty: 0.0,
            key,
            records: vec![RecordRef {
                book: Arc::from("/books/gone.txt"),
                hint: 1,
                window: 0,
                anchor: None,
            }],
            window: 0,
            seg: 0,
            slot: 0,
        };
        let lines = resolver
            .resolve(std::slice::from_ref(&hit), None, &CancellationToken::new())
            .unwrap();
        // Keys recomputed by an earlier search and shared through the cache resolve alike.
        let mut sharing = LiveResolver::new(reader.searcher(), chunk_key, &cache).unwrap();
        sharing.share_keys(Default::default());
        for _ in 0..2 {
            let again = sharing
                .resolve(std::slice::from_ref(&hit), None, &CancellationToken::new())
                .unwrap();
            assert_eq!(again, lines);
        }
        let of = |book: &str| -> Vec<u64> {
            lines
                .iter()
                .filter(|line| line.file_path == book)
                .map(|line| line.segment)
                .collect()
        };
        assert_eq!(of(once), [1]);
        assert_eq!(of(many), (0..31).collect::<Vec<u64>>());
    }

    /// The book directory is built on the semantic pool. With every worker of Rayon's global
    /// pool busy, as a lexical search's results keep it, building it does not wait for them,
    /// and a lexical search started during a cold plan does not wait for the plan (#6997).
    #[test]
    fn the_book_directory_does_not_wait_for_the_global_pool() {
        if !in_pool_test_process() {
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
        for (order, key) in [(0, "/books/a.txt"), (1, "/books/b.txt")] {
            engine
                .add_text_book_placed(
                    "ספר".into(),
                    "/א".into(),
                    key.into(),
                    order,
                    0,
                    "שורה אחת ארוכה דיה לעמוד לבדה בלי הקשר".into(),
                    None,
                    TextStorage::InIndex,
                    None,
                )
                .unwrap();
            engine.commit().unwrap();
        }
        drop(engine);
        let index = Index::open_in_dir(dir.path()).unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let chunk_key = live_chunk_key_field(&index.schema(), dir.path());
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), chunk_key, &cache).unwrap();

        let directory = with_global_pool_busy(|| resolver.directory());
        assert_eq!(directory.unwrap().books.len(), 2);
    }

    #[test]
    fn resolving_hits_does_not_wait_for_the_global_pool() {
        if !in_pool_test_process() {
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
        let passage = "שורה ארוכה דיה לעמוד לבדה בלי הקשר";
        engine
            .add_text_book_placed(
                "ספר".into(),
                "/א".into(),
                "/books/a.txt".into(),
                0,
                0,
                vec![passage; 32].join("\n"),
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        drop(engine);
        let index = Index::open_in_dir(dir.path()).unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let chunk_key = live_chunk_key_field(&index.schema(), dir.path());
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), chunk_key, &cache).unwrap();
        let book = resolver.book("/books/a.txt").unwrap().unwrap();
        let key = recompute_chunk_keys(resolver.searcher(), &book.docs, 0..1).unwrap()[0].unwrap();
        let hit = VectorHit {
            score: 1.0,
            window_penalty: 0.04,
            applied_penalty: 0.0,
            key,
            records: vec![RecordRef {
                book: Arc::from("/books/a.txt"),
                hint: 0,
                window: 0,
                anchor: None,
            }],
            window: 0,
            seg: 0,
            slot: 0,
        };
        let lines = with_global_pool_busy(|| {
            resolver
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap()
        });
        assert_eq!(lines.len(), 32);
        assert!(lines.iter().all(|line| line.file_path == "/books/a.txt"));
    }

    /// Without the key column, a library-backed book reads and normalizes its rows in
    /// parallel inside the shared text resolver, even though key recomputation is serial.
    #[test]
    fn library_coverage_does_not_wait_for_the_global_pool() {
        if !in_pool_test_process() {
            return;
        }
        let _guard = crate::external_text_tests::guard();
        let dir = tempfile::TempDir::new().unwrap();
        let db = dir.path().join("seforim.db");
        let passage = "שורה ארוכה דיה לעמוד לבדה בלי הקשר";
        crate::external_text_tests::write_book(&db, 1, &[passage; 32]);
        crate::api::search_engine::configure_line_source(db.to_string_lossy().into_owned())
            .unwrap();
        let index_dir = dir.path().join("index");
        std::fs::create_dir(&index_dir).unwrap();
        let mut engine = SearchEngine::new(index_dir.to_str().unwrap());
        engine
            .add_text_book_placed(
                "ספר".into(),
                "/א".into(),
                "id:1".into(),
                0,
                0,
                vec![passage; 32].join("\n"),
                None,
                TextStorage::LibraryDb,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        drop(engine);
        let index = Index::open_in_dir(&index_dir).unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), None, &cache).unwrap();
        assert!(!resolver.has_column());
        let book = resolver.book("id:1").unwrap().unwrap();
        let key = recompute_chunk_keys(resolver.searcher(), &book.docs, 0..1).unwrap()[0].unwrap();
        let coverage = with_global_pool_busy(|| {
            resolver
                .coverage(&[key.column_value()], &CancellationToken::new())
                .unwrap()
        });
        assert_eq!(coverage.keyed_lines, 32);
        assert_eq!(coverage.covered_lines, 32);
        assert_eq!(coverage.covered_books, ["id:1"]);
        crate::line_source::reset_for_tests();
    }

    /// A line of 300 distinct words, some 2,000 characters: six windows.
    fn long_line(seed: &str) -> String {
        (0..300)
            .map(|word| format!("{seed}{word}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// One book of `lines` in an index of its own.
    fn windowed_index(dir: &tempfile::TempDir, lines: &[String]) -> (Index, tantivy::IndexReader) {
        let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
        engine
            .add_text_book_placed(
                "ספר".into(),
                "/א".into(),
                "/books/long.txt".into(),
                0,
                0,
                lines.join("\n"),
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        drop(engine);
        let index = Index::open_in_dir(dir.path()).unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        (index, reader)
    }

    fn window_hit(key: ChunkKey, window: u8, book: &str, hint: u32) -> VectorHit {
        VectorHit {
            score: 1.0,
            window_penalty: 0.04,
            applied_penalty: if window == 0 { 0.0 } else { 0.04 },
            key,
            records: vec![RecordRef {
                book: Arc::from(book),
                hint,
                window,
                anchor: None,
            }],
            window,
            seg: 0,
            slot: 0,
        }
    }

    #[test]
    fn pardes_uses_exact_recipe_for_anchors_windows_and_recipe_isolated_caches() {
        use crate::semantic_keys::pardes_chunking;
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        let long = long_line("מילה״מצוטטת");
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, std::slice::from_ref(&long));
        let column = live_chunk_key_field(&index.schema(), dir.path());
        assert!(column.is_some());
        let cache = Mutex::default();
        let library = crate::line_source::query_cache_generation();
        let mut meivin = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
        meivin.share_keys(library);
        let book = meivin.book("/books/long.txt").unwrap().unwrap();
        let meivin_key = meivin.key_at(&book, 0).unwrap().unwrap();
        let config = pardes_chunking();
        let chunker = Chunker::new(config.clone()).unwrap();
        let text = meivin.texts(&book.docs).unwrap();
        let windows = chunker.embedded_windows(
            &[LineRef {
                text: &text[0],
                section: 0,
            }],
            0,
        );
        assert!(windows.len() > 2);
        let mut pardes =
            LiveResolver::for_chunking(reader.searcher(), column, &cache, config).unwrap();
        pardes.share_keys(library);
        assert!(
            !pardes.has_column(),
            "a Meivin column cannot supply Pardes keys"
        );
        assert_ne!(meivin.generation_id(), pardes.generation_id());
        assert_eq!(
            pardes.key_at(&book, 0).unwrap(),
            Some(ChunkKey::of(&windows[0].text))
        );
        assert_ne!(pardes.key_at(&book, 0).unwrap(), Some(meivin_key));
        for window in &windows {
            let hit = window_hit(
                ChunkKey::of(&window.text),
                window.ordinal,
                "/books/long.txt",
                0,
            );
            let found = pardes
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].window, window.ordinal);
        }
        let mut again = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
        again.share_keys(library);
        assert_eq!(again.key_at(&book, 0).unwrap(), Some(meivin_key));
    }

    #[test]
    fn daas_uses_exact_recipe_for_anchors_windows_and_recipe_isolated_caches() {
        use crate::semantic_keys::daas_p256_chunking;
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        let long = long_line("מילה״מצוטטת");
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, std::slice::from_ref(&long));
        let column = live_chunk_key_field(&index.schema(), dir.path());
        assert!(column.is_some());
        let cache = Mutex::default();
        let library = crate::line_source::query_cache_generation();
        let mut meivin = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
        meivin.share_keys(library);
        let book = meivin.book("/books/long.txt").unwrap().unwrap();
        let meivin_key = meivin.key_at(&book, 0).unwrap().unwrap();
        let config = daas_p256_chunking();
        let chunker = Chunker::new(config.clone()).unwrap();
        let text = meivin.texts(&book.docs).unwrap();
        let windows = chunker.embedded_windows(
            &[LineRef {
                text: &text[0],
                section: 0,
            }],
            0,
        );
        assert!(windows.len() > 2);
        let mut daas =
            LiveResolver::for_chunking(reader.searcher(), column, &cache, config).unwrap();
        daas.share_keys(library);
        assert!(
            !daas.has_column(),
            "a Meivin column cannot supply Pardes keys"
        );
        assert_ne!(meivin.generation_id(), daas.generation_id());
        assert_eq!(
            daas.key_at(&book, 0).unwrap(),
            Some(ChunkKey::of(&windows[0].text))
        );
        assert_ne!(daas.key_at(&book, 0).unwrap(), Some(meivin_key));
        for window in &windows {
            let hit = window_hit(
                ChunkKey::of(&window.text),
                window.ordinal,
                "/books/long.txt",
                0,
            );
            let found = daas
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].window, window.ordinal);
        }
        let mut again = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
        again.share_keys(library);
        assert_eq!(again.key_at(&book, 0).unwrap(), Some(meivin_key));
    }

    #[test]
    fn issue34_candidate_and_legacy_keys_do_not_leak_through_shared_cache() {
        let dir = tempfile::TempDir::new().unwrap();
        let main = "דברי תורה והלכה למעשה נמצאים בתוך השורה הזאת בשלמותם";
        let raw = main.replacen("תורה", "תורה<sup>12</sup>", 1);
        let (index, reader) = windowed_index(&dir, &[raw]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        let legacy = ChunkKey::of(&format!(
            "[PASSAGE] {}",
            main.replacen("תורה", "תורה 12", 1)
        ));
        let candidate = ChunkKey::of(&format!("[PASSAGE] {main}"));
        assert_ne!(legacy, candidate);
        for column in [column, None] {
            let cache = Mutex::default();
            for (config, expected, rejected) in [
                (production_chunking(), legacy, candidate),
                (
                    crate::semantic_keys::next_production_chunking(),
                    candidate,
                    legacy,
                ),
                (production_chunking(), legacy, candidate),
                (
                    crate::semantic_keys::next_production_chunking(),
                    candidate,
                    legacy,
                ),
            ] {
                let mut resolver = LiveResolver::new(reader.searcher(), column, &cache)
                    .unwrap()
                    .with_chunking(config)
                    .unwrap();
                resolver.share_keys(Default::default());
                let book = resolver.book("/books/long.txt").unwrap().unwrap();
                assert_eq!(resolver.key_at(&book, 0).unwrap(), Some(expected));
                let good = window_hit(expected, 0, "/books/long.txt", 0);
                let found = resolver
                    .resolve(&[good], None, &CancellationToken::new())
                    .unwrap();
                assert_eq!(
                    found
                        .iter()
                        .map(|line| (line.segment, line.window))
                        .collect::<Vec<_>>(),
                    [(0, 0)]
                );
                let wrong = window_hit(rejected, 0, "/books/long.txt", 0);
                assert!(resolver
                    .resolve(&[wrong], None, &CancellationToken::new())
                    .unwrap()
                    .is_empty());
            }
        }
    }

    #[test]
    fn issue34_note_only_line_resolves_as_window_zero() {
        let body = "הערת שוליים עצמאית ארוכה דיה כדי להימצא לפי משמעותה";
        let raw =
            format!("<sup class=\"footnote-marker\">12</sup><i class=\"footnote\">{body}</i>");
        let prepared = crate::semantic_source::prepare_line(&raw);
        assert!(prepared.semantic_text.is_empty());
        assert_eq!(prepared.semantic_notes, [body]);
        let expected = ChunkKey::of(&format!("[PASSAGE] {body}"));
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &[raw]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache)
                .unwrap()
                .with_chunking(crate::semantic_keys::next_production_chunking())
                .unwrap();
            let book = resolver.book("/books/long.txt").unwrap().unwrap();
            assert_eq!(resolver.key_at(&book, 0).unwrap(), Some(expected));
            let found = resolver
                .resolve(
                    &[window_hit(expected, 0, "/books/long.txt", 0)],
                    None,
                    &CancellationToken::new(),
                )
                .unwrap();
            assert_eq!(
                found
                    .iter()
                    .map(|line| (line.segment, line.window))
                    .collect::<Vec<_>>(),
                [(0, 0)]
            );
        }
    }

    #[test]
    fn issue34_equal_short_main_and_note_keep_note_window_one() {
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        use otzaria_semantic_search::semantic::chunker::Chunker;
        let main = "הלכה א";
        let raw = vec![
            "ההקשר שלפני השורה הקצרה עוסק בהלכה אחרת".to_string(),
            format!("{main} <i class=\"footnote\">{main}</i>"),
            "השורה שאחריה משלימה את הטיעון המרכזי בספר".to_string(),
        ];
        let prepared: Vec<_> = raw
            .iter()
            .map(|line| crate::semantic_source::prepare_line(line))
            .collect();
        assert_eq!(prepared[1].semantic_text, main);
        assert_eq!(prepared[1].semantic_notes, [main]);
        let refs: Vec<_> = prepared
            .iter()
            .map(|line| LineRef {
                text: &line.semantic_text,
                section: 0,
            })
            .collect();
        let windows = Chunker::new(crate::semantic_keys::next_production_chunking())
            .unwrap()
            .embedded_windows_with_notes(&refs, 1, &prepared[1].semantic_notes);
        let note = ChunkKey::of(&format!("[PASSAGE] {main}"));
        assert_eq!(windows.len(), 2);
        assert_ne!(ChunkKey::of(&windows[0].text), note);
        assert_eq!(
            (windows[1].ordinal, ChunkKey::of(&windows[1].text)),
            (1, note)
        );
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &raw);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache)
                .unwrap()
                .with_chunking(crate::semantic_keys::next_production_chunking())
                .unwrap();
            let found = resolver
                .resolve(
                    &[window_hit(note, 1, "/books/long.txt", 1)],
                    None,
                    &CancellationToken::new(),
                )
                .unwrap();
            assert_eq!(
                found
                    .iter()
                    .map(|line| (line.segment, line.window))
                    .collect::<Vec<_>>(),
                [(1, 1)]
            );
        }
    }

    #[test]
    fn issue34_long_line_tail_beyond_six_windows_resolves() {
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        use otzaria_semantic_search::semantic::chunker::Chunker;
        let long = (0..1_000)
            .map(|word| format!("מילה{word}"))
            .collect::<Vec<_>>()
            .join(" ");
        let config = crate::semantic_keys::next_production_chunking();
        let chunker = Chunker::new(config.clone()).unwrap();
        let refs = [LineRef {
            text: &long,
            section: 0,
        }];
        chunker.validate_line_coverage(&refs, 0, &[]).unwrap();
        let windows = chunker.embedded_windows(&refs, 0);
        let tail = windows.last().unwrap();
        assert!(tail.ordinal >= 6);
        assert_eq!(tail.chars.end as usize, long.chars().count());
        let key = ChunkKey::of(&tail.text);
        assert!(!crate::semantic_keys::window_keys(&long)
            .iter()
            .any(|(_, old)| *old == key));
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &[long]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache)
                .unwrap()
                .with_chunking(config.clone())
                .unwrap();
            let found = resolver
                .resolve(
                    &[window_hit(key, tail.ordinal, "/books/long.txt", 0)],
                    None,
                    &CancellationToken::new(),
                )
                .unwrap();
            assert_eq!(
                found
                    .iter()
                    .map(|line| (line.segment, line.window))
                    .collect::<Vec<_>>(),
                [(0, tail.ordinal)]
            );
        }
    }

    /// A window hit resolves at or within [`RECOMPUTE_REACH`] of its hint, with its window;
    /// past the reach or in a gone book it stays unresolved, with no pass over the column.
    #[test]
    fn a_window_hit_resolves_to_its_line_near_its_hint_and_nowhere_else() {
        let long = long_line("מילה");
        let (_, key) = crate::semantic_keys::window_keys(&long)[1];
        let opening = "שורה פותחת ארוכה דיה לעמוד לבדה".to_string();
        for (inserted, hint, resolves) in [(0, 1, true), (3, 1, true), (40, 1, false)] {
            let dir = tempfile::TempDir::new().unwrap();
            let mut lines = vec![opening.clone(); 1 + inserted];
            lines.push(long.clone());
            let (index, reader) = windowed_index(&dir, &lines);
            let chunk_key = live_chunk_key_field(&index.schema(), dir.path());
            for column in [chunk_key, None] {
                let cache = Mutex::default();
                let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
                let hit = window_hit(key, 2, "/books/long.txt", hint);
                let lines = resolver
                    .resolve(std::slice::from_ref(&hit), None, &CancellationToken::new())
                    .unwrap();
                let segments: Vec<u64> = lines.iter().map(|line| line.segment).collect();
                if resolves {
                    assert_eq!(segments, [1 + inserted as u64], "inserted {inserted}");
                    let records = resolver.records();
                    assert_eq!(records.len(), 1);
                    assert_eq!(records.values().next().unwrap().window, 2);
                } else {
                    assert!(segments.is_empty(), "inserted {inserted}: {segments:?}");
                }

                let gone = window_hit(key, 2, "/books/gone.txt", hint);
                let lines = resolver
                    .resolve(std::slice::from_ref(&gone), None, &CancellationToken::new())
                    .unwrap();
                assert!(lines.is_empty());
                let generation = resolver.generation_id();
                assert_eq!(cache.lock().unwrap().at(generation).passes, 0);
            }
        }
    }

    /// A long line held twice in its book, 41 lines apart — past the reach — and recorded
    /// once: its repeat is found by its windows, with the column and without.
    #[test]
    fn a_window_hits_repeat_in_its_book_is_found_past_the_reach() {
        let long = long_line("פסוק");
        let (_, key) = crate::semantic_keys::window_keys(&long)[1];
        let mut lines = vec!["שורה פותחת ארוכה דיה לעמוד לבדה".to_string(), long.clone()];
        lines.extend((0..40).map(|n| format!("שורת ביניים מספר {n} ארוכה דיה")));
        lines.push(long);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &lines);
        let chunk_key = live_chunk_key_field(&index.schema(), dir.path());
        for column in [chunk_key, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let hit = window_hit(key, 2, "/books/long.txt", 1);
            let lines = resolver
                .resolve(std::slice::from_ref(&hit), None, &CancellationToken::new())
                .unwrap();
            let segments: Vec<u64> = lines.iter().map(|line| line.segment).collect();
            assert_eq!(segments, [1, 42], "column: {}", column.is_some());
            let records = resolver.records();
            let windows: Vec<u8> = lines
                .iter()
                .map(|line| records[&(line.file_path.clone(), line.line_id)].window)
                .collect();
            assert_eq!(windows, [2, 2]);
        }
    }

    /// A long line's first window is the column's key: a hit on it resolves as every hit
    /// always has, recorded as window 0, and a key past the first is not taken for it.
    #[test]
    fn a_long_lines_first_window_resolves_by_its_column() {
        let long = long_line("תיבה");
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, std::slice::from_ref(&long));
        let chunk_key = live_chunk_key_field(&index.schema(), dir.path());
        assert!(chunk_key.is_some());
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), chunk_key, &cache).unwrap();
        let book = resolver.book("/books/long.txt").unwrap().unwrap();
        let first =
            recompute_chunk_keys(resolver.searcher(), &book.docs, 0..1).unwrap()[0].unwrap();
        let lines = resolver
            .resolve(
                &[window_hit(first, 0, "/books/long.txt", 0)],
                None,
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(resolver.records().values().next().unwrap().window, 0);

        let (_, second) = crate::semantic_keys::window_keys(&long)[0];
        let lines = resolver
            .resolve(
                &[window_hit(second, 0, "/books/long.txt", 0)],
                None,
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(lines.is_empty(), "the column holds only the first window");
    }
    fn parent_key(text: &str) -> ChunkKey {
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        use otzaria_semantic_search::semantic::chunker::Chunker;
        ChunkKey::of(
            &Chunker::new(production_chunking())
                .unwrap()
                .embedded_text(&[LineRef { text, section: 0 }], 0)
                .unwrap(),
        )
    }

    fn occurrence(book: &str, hint: u32, window: u8, anchor: ChunkKey) -> RecordRef {
        RecordRef {
            book: Arc::from(book),
            hint,
            window,
            anchor: Some(anchor),
        }
    }

    #[test]
    fn mixed_anchor_and_window_occurrences_both_resolve() {
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        use otzaria_semantic_search::semantic::chunker::Chunker;
        let long = long_line("מילה");
        let windows = Chunker::new(production_chunking())
            .unwrap()
            .embedded_windows(
                &[LineRef {
                    text: &long,
                    section: 0,
                }],
                0,
            );
        let key = ChunkKey::of(&windows[1].text);
        let span = windows[1].chars.clone();
        let piece: String = long
            .chars()
            .skip(span.start as usize)
            .take((span.end - span.start) as usize)
            .collect();
        let parent = parent_key(&long);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &[long, piece]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let mut hit = window_hit(key, 0, "/books/long.txt", 0);
            hit.records = vec![
                occurrence("/books/long.txt", 0, 1, parent),
                occurrence("/books/long.txt", 1, 0, key),
            ];
            let lines = resolver
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap();
            assert_eq!(
                lines
                    .iter()
                    .map(|line| (line.segment, line.window))
                    .collect::<Vec<_>>(),
                [(1, 0), (0, 1)]
            );
        }
    }

    #[test]
    fn repeated_window_under_distinct_parents_resolves_each_occurrence() {
        let first = format!("{}{}", "אלף ".repeat(96), long_line("משותף"));
        let second = format!("{}{}", "בית ".repeat(96), long_line("משותף"));
        let keys_a = crate::semantic_keys::window_keys(&first);
        let keys_b = crate::semantic_keys::window_keys(&second);
        let (window, key) = keys_a
            .iter()
            .copied()
            .find(|(_, key)| keys_b.iter().any(|(_, other)| key == other))
            .unwrap();
        let records = vec![
            occurrence("/books/long.txt", 0, window, parent_key(&first)),
            occurrence("/books/long.txt", 1, window, parent_key(&second)),
        ];
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &[first, second]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let mut hit = window_hit(key, window, "/books/long.txt", 0);
            hit.records = records.clone();
            let lines = resolver
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap();
            assert_eq!(
                lines.iter().map(|line| line.segment).collect::<Vec<_>>(),
                [0, 1]
            );
        }
    }

    #[test]
    fn parent_anchor_finds_windows_after_arbitrary_line_insertions() {
        let long = long_line("מילה");
        let (window, key) = crate::semantic_keys::window_keys(&long)[1];
        let anchor = parent_key(&long);
        let mut lines =
            vec!["שורת ביניים ארוכה דיה לעמוד לבדה".to_string(); 41];
        lines.push(long);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &lines);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let mut hit = window_hit(key, window, "/books/long.txt", 1);
            hit.records = vec![occurrence("/books/long.txt", 1, window, anchor)];
            let found = resolver
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap();
            assert_eq!(
                found.iter().map(|line| line.segment).collect::<Vec<_>>(),
                [41]
            );
            if column.is_some() {
                let live = LiveKeys::new(&resolver, 1).unwrap();
                let refreshed = live
                    .resolve_record(
                        key,
                        &occurrence("/books/long.txt", 1, window, anchor),
                        &CancellationToken::new(),
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(refreshed[0].hint, 41);
            }
        }
    }

    /// The key of line `index` of `lines`, in its book: a short line's borrows its
    /// neighbours' context.
    fn key_in(lines: &[String], index: usize) -> ChunkKey {
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        use otzaria_semantic_search::semantic::chunker::Chunker;
        let refs: Vec<LineRef<'_>> = lines
            .iter()
            .map(|text| LineRef { text, section: 0 })
            .collect();
        ChunkKey::of(
            &Chunker::new(production_chunking())
                .unwrap()
                .embedded_text(&refs, index)
                .unwrap(),
        )
    }

    /// A short line that shares its neighbour's vector is an alias record of the neighbour's
    /// hit: found at its hint by its own key, found where an insertion moved it, and not
    /// found once its text, and so its key, changed. It comes back as window 255, and a
    /// compaction re-anchors it as an alias of its own key. The hit holds the alias record
    /// alone: with its owner's, the owner's row stands for it.
    #[test]
    fn an_alias_resolves_the_short_line_by_its_own_key() {
        let neighbour = "שורה ארוכה דיה לעמוד לבדה בספר".to_string();
        let short = "קצרה מאד".to_string();
        // Two lines either side: the short line's key is its context's, which an insertion
        // above all of them leaves alone.
        let base = vec![
            "השורה הראשונה של הספר כולו".to_string(),
            "השורה השנייה של הספר כולו".to_string(),
            neighbour,
            short,
            "עוד שורה ארוכה שאחריה בספר".into(),
            "והאחרונה שבשורות הספר כולו".into(),
        ];
        let (key, anchor) = (key_in(&base, 2).narrowed(), key_in(&base, 3).narrowed());
        let hit = || {
            let mut hit = window_hit(key, 0, "/books/long.txt", 2);
            hit.records = vec![occurrence("/books/long.txt", 3, ALIAS_WINDOW, anchor)];
            hit
        };
        let mut moved = vec!["שורת פתיחה חדשה ארוכה למדי".to_string(); 3];
        moved.extend(base.iter().cloned());
        let mut changed = base.clone();
        changed[3] = "קצרה אחרת".to_string();
        for (lines, expected) in [
            (&base, vec![(3, ALIAS_WINDOW)]),
            (&moved, vec![(6, ALIAS_WINDOW)]),
            (&changed, vec![]),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let (index, reader) = windowed_index(&dir, lines);
            let column = live_chunk_key_field(&index.schema(), dir.path());
            for column in [column, None] {
                let cache = Mutex::default();
                let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
                let found = resolver
                    .resolve(&[hit()], None, &CancellationToken::new())
                    .unwrap();
                let mut found: Vec<(u64, u8)> = found
                    .iter()
                    .map(|line| (line.segment, line.window))
                    .collect();
                found.sort_unstable();
                assert_eq!(found, expected, "column: {}", column.is_some());
                if column.is_some() && !expected.is_empty() {
                    let live = LiveKeys::new(&resolver, 1).unwrap();
                    let refreshed = live
                        .resolve_record(
                            key,
                            &occurrence("/books/long.txt", 3, ALIAS_WINDOW, anchor),
                            &CancellationToken::new(),
                        )
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        refreshed
                            .iter()
                            .map(|record| (record.hint, record.window, record.anchor))
                            .collect::<Vec<_>>(),
                        [(expected[0].0 as u32, ALIAS_WINDOW, Some(anchor))]
                    );
                }
            }
        }
    }

    /// A format-3 set's keys are their first eight bytes: its hits and anchors resolve as
    /// the full keys do, and a record re-anchored for it keeps the set's width.
    #[test]
    fn narrow_keys_resolve_and_re_anchor_at_their_width() {
        let long = long_line("מילה");
        let (window, key) = crate::semantic_keys::window_keys(&long)[1];
        let (key, anchor) = (key.narrowed(), parent_key(&long).narrowed());
        let short = "שורת ביניים ארוכה דיה לעמוד לבדה".to_string();
        let short_key = parent_key(&short).narrowed();
        let mut lines = vec![short; 3];
        lines.push(long);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &lines);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let mut hit = window_hit(key, window, "/books/long.txt", 1);
            hit.records = vec![occurrence("/books/long.txt", 1, window, anchor)];
            let mut line = window_hit(short_key, 0, "/books/long.txt", 0);
            line.records[0].anchor = Some(short_key);
            let found = resolver
                .resolve(&[hit, line], None, &CancellationToken::new())
                .unwrap();
            let mut found: Vec<_> = found
                .iter()
                .map(|line| (line.hit, line.segment, line.window))
                .collect();
            found.sort_unstable();
            assert_eq!(found, [(0, 3, window), (1, 0, 0), (1, 1, 0), (1, 2, 0)]);
            if column.is_some() {
                let live = LiveKeys::new(&resolver, 1).unwrap();
                let refreshed = live
                    .resolve_record(
                        key,
                        &occurrence("/books/long.txt", 1, window, anchor),
                        &CancellationToken::new(),
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    refreshed
                        .iter()
                        .map(|record| (record.hint, record.anchor))
                        .collect::<Vec<_>>(),
                    [(3, Some(anchor))]
                );
            }
        }
    }

    #[test]
    fn window_parent_can_move_to_another_book() {
        let long = long_line("מילה");
        let (window, key) = crate::semantic_keys::window_keys(&long)[1];
        let anchor = parent_key(&long);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &[long]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
        let mut hit = window_hit(key, window, "/books/gone.txt", 0);
        hit.records = vec![occurrence("/books/gone.txt", 0, window, anchor)];
        let found = resolver
            .resolve(&[hit], None, &CancellationToken::new())
            .unwrap();
        assert_eq!(found[0].file_path, "/books/long.txt");
        assert_eq!(found[0].window, window);
    }

    #[test]
    fn changed_parent_does_not_hide_unchanged_window_at_hint() {
        let long = long_line("מילה");
        let (window, key) = crate::semantic_keys::window_keys(&long)[1];
        let anchor = parent_key(&long);
        let changed = long.replacen("מילה0", "תיבה0", 1);
        assert_ne!(parent_key(&changed), anchor);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &[changed]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
        let mut hit = window_hit(key, window, "/books/long.txt", 0);
        hit.records = vec![occurrence("/books/long.txt", 0, window, anchor)];
        assert_eq!(
            resolver
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn line_dedup_uses_occurrence_adjusted_score_and_highlight() {
        let long = long_line("מילה");
        let (window, key) = crate::semantic_keys::window_keys(&long)[1];
        let anchor = parent_key(&long);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &[long]);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        let cache = Mutex::default();
        let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
        let mut inner = window_hit(key, 0, "/books/long.txt", 0);
        inner.records = vec![occurrence("/books/long.txt", 0, window, anchor)];
        // This hit entered top-k as a cheap alias (.01), while the resolved long-window
        // occurrence still owes its normal .20 penalty. Reusing window_penalty as the
        // scan's applied cost would restore the wrong score and beat the anchor below.
        inner.window = ALIAS_WINDOW;
        inner.window_penalty = 0.20;
        inner.applied_penalty = 0.01;
        inner.score = 0.89;
        let mut first = window_hit(anchor, 0, "/books/long.txt", 0);
        first.score = 0.88;
        let found = resolver
            .resolve(&[inner, first], None, &CancellationToken::new())
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].hit, 1);
        assert_eq!(found[0].window, 0);
        assert_eq!(resolver.records().values().next().unwrap().window, 0);
    }
    #[test]
    fn repeated_source_audit_keeps_linear_output_without_display_cap() {
        const LINES: usize = 500;
        let long = long_line("מילה");
        let anchor = parent_key(&long);
        let (window, inner) = crate::semantic_keys::window_keys(&long)[0];
        let keys: Vec<_> = std::iter::once((0, anchor.0))
            .chain(
                crate::semantic_keys::window_keys(&long)
                    .into_iter()
                    .map(|(window, key)| (window, key.0)),
            )
            .collect();
        let lines = vec![long; LINES];
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &lines);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        let records: Vec<_> = (0..LINES as u32)
            .flat_map(|hint| {
                [
                    (anchor, occurrence("/books/long.txt", hint, 0, anchor)),
                    (inner, occurrence("/books/long.txt", hint, window, anchor)),
                ]
            })
            .collect();
        let line_keys = vec![keys; LINES];
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let audit = resolver
                .audit_records(
                    "/books/long.txt",
                    &records,
                    &line_keys,
                    &CancellationToken::new(),
                )
                .unwrap();
            assert_eq!(audit.records.len(), 2 * LINES);
            assert_eq!(audit.reached.len(), 2 * LINES);
            assert!(audit
                .records
                .iter()
                .all(|record| record.at_hint && record.resolved));
            for hint in 0..LINES as u32 {
                assert!(audit.reached.contains(&(hint, 0, anchor.0)));
                assert!(audit.reached.contains(&(hint, window, inner.0)));
            }
        }
    }
    #[test]
    fn repeated_alias_lines_all_resolve() {
        let (lines, key, anchor) = alias_blocks();
        assert_eq!(key_in(&lines, 9).narrowed(), anchor);
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &lines);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let mut hit = window_hit(key, 0, "/books/long.txt", 2);
            hit.records = vec![occurrence("/books/long.txt", 3, ALIAS_WINDOW, anchor)];
            let found = resolver
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap();
            let mut aliases: Vec<_> = found
                .iter()
                .map(|line| (line.segment, line.window))
                .collect();
            aliases.sort_unstable();
            assert_eq!(
                aliases,
                [(3, ALIAS_WINDOW), (9, ALIAS_WINDOW)],
                "column: {}",
                column.is_some()
            );
        }
    }

    /// The lines of [`repeated_alias_lines_all_resolve`]'s book: two blocks of a long line and
    /// the short line aliased to it, and a third whose short line has another key.
    fn alias_blocks() -> (Vec<String>, ChunkKey, ChunkKey) {
        let block: Vec<String> = [
            "השורה הראשונה של הספר כולו",
            "השורה השנייה של הספר כולו",
            "שורה ארוכה דיה לעמוד לבדה בספר",
            "קצרה מאד",
            "עוד שורה ארוכה שאחריה בספר",
            "והאחרונה שבשורות הספר כולו",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let mut changed = block.clone();
        changed[1] = "הקשר אחר משנה את מפתח השורה הקצרה".to_string();
        let lines = [block.clone(), block, changed].concat();
        let key = key_in(&lines, 2).narrowed();
        let anchor = key_in(&lines, 3).narrowed();
        (lines, key, anchor)
    }

    /// A short line found through its owner's vector would repeat the owner's match: where
    /// the owner is a row, the alias row is left out, in every block the hit reaches.
    #[test]
    fn an_alias_is_left_out_where_its_owner_is_a_row() {
        let (lines, key, anchor) = alias_blocks();
        let dir = tempfile::TempDir::new().unwrap();
        let (index, reader) = windowed_index(&dir, &lines);
        let column = live_chunk_key_field(&index.schema(), dir.path());
        for column in [column, None] {
            let cache = Mutex::default();
            let resolver = LiveResolver::new(reader.searcher(), column, &cache).unwrap();
            let mut hit = window_hit(key, 0, "/books/long.txt", 2);
            hit.records
                .push(occurrence("/books/long.txt", 3, ALIAS_WINDOW, anchor));
            let found = resolver
                .resolve(&[hit], None, &CancellationToken::new())
                .unwrap();
            let mut rows: Vec<_> = found
                .iter()
                .map(|line| (line.segment, line.window))
                .collect();
            rows.sort_unstable();
            assert_eq!(
                rows,
                [(2, 0), (8, 0), (14, 0)],
                "column: {}",
                column.is_some()
            );
            // The lines left out keep no record for a lexical hit on them to read.
            let mut recorded: Vec<_> = resolver.records().into_keys().collect();
            recorded.sort_unstable();
            let mut listed: Vec<_> = found
                .iter()
                .map(|line| (line.file_path.clone(), line.line_id))
                .collect();
            listed.sort_unstable();
            assert_eq!(recorded, listed, "column: {}", column.is_some());
        }
    }

    /// Only the owner hides an alias: a row of the same text in another book, or one of
    /// another hit next to the short line, leaves it the short line's only row.
    #[test]
    fn an_alias_stays_without_its_owner_beside_it() {
        let line = |hit: u32, file: &str, segment: u64, window: u8| ResolvedLine {
            window,
            hit,
            line_id: segment,
            file_path: file.to_string(),
            section_id: 0,
            line_hash: 0,
            segment,
            is_pdf: false,
            facets: Arc::default(),
            title: String::new(),
            reference: String::new(),
        };
        let rows = |lines: &[ResolvedLine]| -> Vec<(u32, String, u64, u8)> {
            lines
                .iter()
                .map(|line| (line.hit, line.file_path.clone(), line.segment, line.window))
                .collect()
        };
        let mut lines = vec![
            line(0, "/a", 10, ALIAS_WINDOW),
            line(0, "/b", 9, 0),
            line(1, "/a", 9, 0),
            line(0, "/a", 13, 0),
            line(0, "/a", 20, ALIAS_WINDOW),
            line(0, "/a", 22, 0),
            line(0, "/a", 31, ALIAS_WINDOW),
            line(0, "/a", 30, 0),
        ];
        // Before the line dedupe: a short line hidden here may still stand by another hit.
        assert_eq!(
            drop_listed_owners_aliases(&mut lines),
            [("/a".to_string(), 20), ("/a".to_string(), 31)]
        );
        assert_eq!(
            rows(&lines),
            rows(&[
                line(0, "/a", 10, ALIAS_WINDOW),
                line(0, "/b", 9, 0),
                line(1, "/a", 9, 0),
                line(0, "/a", 13, 0),
                line(0, "/a", 22, 0),
                line(0, "/a", 30, 0),
            ])
        );
    }
}
