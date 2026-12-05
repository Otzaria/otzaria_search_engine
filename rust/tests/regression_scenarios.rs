//! Issue #106 regression scenarios (`resources/perf/regression_scenarios.json`) through the
//! public API, on a read-only real index or a generated synthetic one.
//!
//! `measure_regression_scenarios` is opt-in. `OTZ_INDEX` names the index (open a `cp -c`
//! copy: the reader takes a lock file there); without it the synthetic index is measured.
//! Optional: `OTZ_LIBRARY_DB`, `OTZ_LEXICAL_DB`, `OTZ_OUT` (JSONL, default
//! `regression_scenarios.jsonl`), `OTZ_RUNS` (20 cold and 20 warm runs), `OTZ_TYPING_RUNS`
//! (3), `OTZ_TYPING_MS` (120), `OTZ_ONLY` (ids, `,`-separated), `OTZ_SCENARIOS` (file).
//! Arguments marked `// measurement adapter:` are what `tool/perf_scenarios.py` drops for
//! revisions predating them.

#[allow(dead_code)]
#[path = "../src/perf_manifest.rs"]
mod perf_manifest;

use perf_manifest::{process_usage, Hashing, ProcessUsage};
use search_engine::api::library_indexing::{
    IndexingCancellationToken, LibraryBookInput, LibraryBookSource,
};
use search_engine::api::search_engine::{
    configure_line_source, ResultGrouping, ResultsOrder, SearchEngine, SearchResult, SearchScope,
    SemanticLexicalMode, TextStorage, UserRegexCancellationToken,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Allocations and requested bytes of the whole process: a work counter beside the clock.
struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Relaxed);
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Relaxed);
        System.alloc_zeroed(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Relaxed);
        ALLOCATED_BYTES.fetch_add(new_size as u64, Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Deserialize)]
struct ScenarioFile {
    version: u32,
    scenarios: Vec<Scenario>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Exact,
    Advanced,
    Fuzzy,
    Regex,
    /// The smart search's lexical half (Fuzzy at `distance`); the vector half needs a
    /// writable engine and is measured by `smart_search_bench::semantic_pages`.
    Smart,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    id: String,
    #[serde(default)]
    source: Option<String>,
    classes: Vec<String>,
    mode: Mode,
    query: String,
    #[serde(default)]
    negative_query: String,
    #[serde(default)]
    distance: u32,
    #[serde(default)]
    options: BTreeMap<String, BTreeMap<String, bool>>,
    #[serde(default)]
    search_scope: Option<String>,
    #[serde(default)]
    book_title: Option<String>,
    #[serde(default)]
    order: Option<String>,
    #[serde(default)]
    grouping: Option<String>,
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    match_nikud: bool,
    #[serde(default)]
    typing: bool,
    #[serde(default)]
    background_query: Option<String>,
}

fn default_limit() -> u32 {
    100
}

impl Scenario {
    fn order(&self) -> ResultsOrder {
        match self.order.as_deref() {
            Some("relevance") => ResultsOrder::Relevance,
            Some("generation") => ResultsOrder::Generation,
            None | Some("catalogue") => ResultsOrder::Catalogue,
            Some(other) => panic!("{}: unknown order {other}", self.id),
        }
    }

    fn grouping(&self) -> Option<ResultGrouping> {
        match self.grouping.as_deref() {
            None => None,
            Some("SameSection") => Some(ResultGrouping::SameSection),
            Some("IdenticalText") => Some(ResultGrouping::IdenticalText),
            Some(other) => panic!("{}: unknown grouping {other}", self.id),
        }
    }

    fn search_scope(&self) -> SearchScope {
        match self.search_scope.as_deref() {
            None | Some("WordDistance") => SearchScope::WordDistance,
            Some("SameParagraph") => SearchScope::SameParagraph,
            Some("SameSection") => SearchScope::SameSection,
            Some(other) => panic!("{}: unknown search scope {other}", self.id),
        }
    }

    /// The engine's `"{word}_{index}"` option keys for `query` (a typing prefix included).
    fn options_for(&self, query: &str) -> HashMap<String, HashMap<String, bool>> {
        let mut keyed = HashMap::new();
        for (index, word) in query.split_whitespace().enumerate() {
            for key in ["*".to_string(), index.to_string()] {
                if let Some(options) = self.options.get(&key) {
                    keyed
                        .entry(format!("{word}_{index}"))
                        .or_insert_with(HashMap::new)
                        .extend(options.iter().map(|(k, v)| (k.clone(), *v)));
                }
            }
        }
        keyed
    }

    /// Prefixes as typed one character at a time; none ends in a space.
    fn typed_prefixes(&self) -> Vec<String> {
        let mut prefixes = Vec::new();
        let mut prefix = String::new();
        for ch in self.query.chars() {
            prefix.push(ch);
            if !ch.is_whitespace() {
                prefixes.push(prefix.clone());
            }
        }
        prefixes
    }
}

fn load_scenarios() -> Vec<Scenario> {
    let path = std::env::var_os("OTZ_SCENARIOS").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/perf/regression_scenarios.json"),
        PathBuf::from,
    );
    let file: ScenarioFile =
        serde_json::from_slice(&std::fs::read(&path).expect("scenario file")).expect("scenarios");
    assert_eq!(file.version, 1, "unsupported scenario file version");
    file.scenarios
}

/// A point in time with the process counters at it.
#[derive(Clone, Copy)]
struct Probe {
    at: Instant,
    usage: ProcessUsage,
    allocations: u64,
    bytes: u64,
}

impl Probe {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            usage: process_usage(),
            allocations: ALLOCATIONS.load(Relaxed),
            bytes: ALLOCATED_BYTES.load(Relaxed),
        }
    }

    fn ms_since(&self, start: &Probe) -> f64 {
        (self.at - start.at).as_secs_f64() * 1000.0
    }

    fn since(&self, start: &Probe) -> Value {
        json!({
            "ms": self.ms_since(start),
            "cpu_ms": self.usage.cpu_since(start.usage).map(|s| s * 1000.0),
            "allocations": self.allocations - start.allocations,
            "alloc_bytes": self.bytes - start.bytes,
        })
    }
}

/// One execution of a scenario: its stages, what it returned, and digests of that.
#[derive(Default)]
struct Outcome {
    stages: Vec<(&'static str, Value)>,
    total_ms: f64,
    hits: usize,
    total: Option<u32>,
    truncated: bool,
    books: Option<usize>,
    digest: String,
    identity_digest: String,
    counts_digest: String,
    error: Option<String>,
}

impl Outcome {
    fn cancelled(&self) -> bool {
        self.error
            .as_deref()
            .is_some_and(|e| e.to_lowercase().contains("cancel"))
    }

    fn to_json(&self) -> Value {
        json!({
            "stages": self.stages.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<serde_json::Map<_, _>>(),
            "total_ms": self.total_ms, "hits": self.hits, "total": self.total,
            "truncated": self.truncated, "books": self.books, "digest": self.digest,
            "identity_digest": self.identity_digest, "counts_digest": self.counts_digest,
            "error": self.error,
        })
    }

    /// Runs `f` as stage `name`; a failure ends the execution.
    fn stage<T>(&mut self, name: &'static str, f: impl FnOnce() -> anyhow::Result<T>) -> Option<T> {
        if self.error.is_some() {
            return None;
        }
        let start = Probe::now();
        let result = f();
        self.stages.push((name, Probe::now().since(&start)));
        result.map_err(|e| self.error = Some(format!("{e:#}"))).ok()
    }
}

fn sha(parts: impl FnOnce(&mut Sha256)) -> String {
    let mut hasher = Sha256::new();
    parts(&mut hasher);
    hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn field(hasher: &mut Sha256, value: impl AsRef<[u8]>) {
    let bytes = value.as_ref();
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn digest_results(out: &mut Outcome, results: &[SearchResult]) {
    out.hits = results.len();
    out.digest = sha(|h| {
        for r in results {
            for part in [&r.title, &r.reference, &r.file_path, &r.text] {
                field(h, part);
            }
            field(
                h,
                format!("{}:{}:{}:{}", r.id, r.segment, r.merged_count, r.is_pdf),
            );
            for s in &r.merged {
                field(h, format!("{}:{}:{}", s.id, s.segment, s.file_path));
            }
        }
    });
    out.identity_digest = sha(|h| {
        for r in results {
            field(h, format!("{}:{}:{}", r.id, r.segment, r.file_path));
            for s in &r.merged {
                field(h, format!("{}:{}", s.id, s.file_path));
            }
        }
    });
}

fn digest_counts(out: &mut Outcome, total: u32, truncated: bool, books: &HashMap<String, u32>) {
    out.total = Some(total);
    out.truncated |= truncated;
    out.books = Some(books.len());
    let mut sorted: Vec<_> = books.iter().collect();
    sorted.sort();
    out.counts_digest = sha(|h| {
        field(h, format!("{total}:{truncated}"));
        for (book, count) in sorted {
            field(h, format!("{book}={count}"));
        }
    });
}

/// Runs `query` (the scenario's, or a typed prefix of it) as the application would: the
/// page, then the total, then the per-book counts.
fn execute(
    engine: &SearchEngine,
    s: &Scenario,
    facets: &[String],
    query: &str,
    id: Option<u32>,
) -> Outcome {
    let start = Probe::now();
    let mut out = Outcome::default();
    let q = || query.to_string();
    let f = || facets.to_vec();
    let nikud = s.match_nikud;
    let options = s.options_for(query);
    match s.mode {
        Mode::Exact => {
            if let Some(page) = out.stage("page", || {
                engine.search_exact(
                    q(),
                    f(),
                    s.limit,
                    s.offset,
                    s.order(),
                    nikud,
                    false,
                    s.grouping(),
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            }) {
                digest_results(&mut out, &page);
            }
            let count = out.stage("count", || {
                engine.count_exact_with_status(
                    q(),
                    f(),
                    nikud,
                    false,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            let books = out.stage("books", || {
                engine.count_by_book_exact_with_status(
                    q(),
                    f(),
                    nikud,
                    false,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            if let (Some(count), Some(books)) = (count, books) {
                digest_counts(
                    &mut out,
                    count.count,
                    count.truncated || books.truncated,
                    &books.counts,
                );
            }
        }
        Mode::Advanced => {
            let negative = || s.negative_query.clone();
            if let Some(page) = out.stage("page", || {
                engine.search_advanced(
                    q(),
                    negative(),
                    f(),
                    s.limit,
                    s.offset,
                    s.distance,
                    0,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    options.clone(),
                    HashMap::new(),
                    s.order(),
                    nikud,
                    false,
                    s.search_scope(),
                    SearchScope::WordDistance,
                    s.grouping(),
                    None,
                    None,
                    None,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            }) {
                digest_results(&mut out, &page);
            }
            let count = out.stage("count", || {
                engine.count_advanced_with_status(
                    q(),
                    negative(),
                    f(),
                    s.distance,
                    0,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    options.clone(),
                    HashMap::new(),
                    nikud,
                    false,
                    s.search_scope(),
                    SearchScope::WordDistance,
                    None,
                    None,
                    None,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            let books = out.stage("books", || {
                engine.count_by_book_advanced_with_status(
                    q(),
                    negative(),
                    f(),
                    s.distance,
                    0,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    options.clone(),
                    HashMap::new(),
                    nikud,
                    false,
                    s.search_scope(),
                    SearchScope::WordDistance,
                    None,
                    None,
                    None,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            if let (Some(count), Some(books)) = (count, books) {
                digest_counts(
                    &mut out,
                    count.count,
                    count.truncated || books.truncated,
                    &books.counts,
                );
            }
        }
        Mode::Fuzzy => {
            let distance = s.distance as u8;
            if let Some(page) = out.stage("page", || {
                engine.search_fuzzy(
                    q(),
                    f(),
                    s.limit,
                    s.offset,
                    distance,
                    s.order(),
                    nikud,
                    false,
                    s.grouping(),
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            }) {
                digest_results(&mut out, &page);
            }
            let count = out.stage("count", || {
                engine.count_fuzzy_with_status(
                    q(),
                    f(),
                    distance,
                    nikud,
                    false,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            let books = out.stage("books", || {
                engine.count_by_book_fuzzy_with_status(
                    q(),
                    f(),
                    distance,
                    nikud,
                    false,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            if let (Some(count), Some(books)) = (count, books) {
                digest_counts(
                    &mut out,
                    count.count,
                    count.truncated || books.truncated,
                    &books.counts,
                );
            }
        }
        // The public API has no regex page outside a Dart stream sink: counts only.
        Mode::Regex => {
            let token = UserRegexCancellationToken::new();
            let count = out.stage("count", || {
                engine.count_user_regex(
                    q(),
                    f(),
                    &token,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            let books = out.stage("books", || {
                engine.count_by_book_user_regex(
                    q(),
                    f(),
                    &token,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            });
            if let (Some(count), Some(books)) = (count, books) {
                digest_counts(
                    &mut out,
                    count.count,
                    count.truncated || books.truncated,
                    &books.counts,
                );
            }
        }
        Mode::Smart => {
            if let Some(page) = out.stage("page", || {
                engine.search_smart_lexical(
                    q(),
                    f(),
                    s.limit,
                    s.offset,
                    SemanticLexicalMode::Fuzzy,
                    s.distance as u8,
                    s.order(),
                    nikud,
                    false,
                    id,
                    None, // measurement adapter: optional bold-only scope
                    None, // measurement adapter: optional line-range scope
                )
            }) {
                digest_results(&mut out, &page);
            }
        }
    }
    out.total_ms = Probe::now().ms_since(&start);
    out
}

/// Where the scenarios run, and the library database its text comes from.
struct Target {
    engine: SearchEngine,
    synthetic: bool,
    library_db: Option<PathBuf>,
}

/// The topics facet of `book_title`, as the application's in-book search builds it: the
/// category path, then the book's key (`id:<book id>` for an official book).
fn book_facets(target: &Target, s: &Scenario) -> Vec<String> {
    let Some(title) = &s.book_title else {
        return Vec::new();
    };
    let facet = if target.synthetic {
        format!("/ספרייה/{title}")
    } else {
        let db = target
            .library_db
            .as_ref()
            .unwrap_or_else(|| panic!("{}: a book scope needs OTZ_LIBRARY_DB", s.id));
        let connection = rusqlite::Connection::open_with_flags(
            db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let (book, mut category): (i64, Option<i64>) = connection
            .query_row(
                "SELECT id, categoryId FROM book WHERE title = ?1 ORDER BY id LIMIT 1",
                [title],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or_else(|e| panic!("{}: book {title}: {e}", s.id));
        let mut path = vec![format!("id:{book}")];
        while let Some(id) = category {
            let (parent, name): (Option<i64>, String) = connection
                .query_row(
                    "SELECT parentId, title FROM category WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            path.push(name);
            category = parent;
        }
        path.reverse();
        format!("/{}", path.join("/"))
    };
    let word = s.query.split_whitespace().next().unwrap_or_default();
    let probe = target
        .engine
        .count_by_book_exact_with_status(
            word.into(),
            vec![facet.clone()],
            false,
            false,
            None,
            None, // measurement adapter: optional bold-only scope
            None, // measurement adapter: optional line-range scope
        )
        .unwrap();
    assert!(
        !probe.counts.is_empty(),
        "{}: no book under the facet {facet} has {word}",
        s.id
    );
    vec![facet]
}

/// Paste and incremental typing: every keystroke cancels the previous request and starts
/// the next, `interval` apart, as the application's search field does.
fn typing(
    engine: &SearchEngine,
    s: &Scenario,
    facets: &[String],
    interval: Duration,
    first_id: u32,
) -> Value {
    let prefixes = s.typed_prefixes();
    let start = Probe::now();
    let mut keystrokes = Vec::new();
    let mut cancels = vec![None; prefixes.len()];
    let finished: Vec<(Outcome, Instant)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (i, prefix) in prefixes.iter().enumerate() {
            if i > 0 {
                engine.cancel_lexical_search(first_id + i as u32 - 1);
                cancels[i - 1] = Some(Instant::now());
            }
            keystrokes.push(Instant::now());
            let id = first_id + i as u32;
            handles.push(scope.spawn(move || {
                let outcome = execute(engine, s, facets, prefix, Some(id));
                (outcome, Instant::now())
            }));
            if i + 1 < prefixes.len() {
                std::thread::sleep(interval);
            }
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let end = Probe::now();
    let ms = |from: Instant, to: Instant| to.saturating_duration_since(from).as_secs_f64() * 1000.0;
    let mut drains = Vec::new();
    let mut finished_before_cancel = 0;
    for (i, (_, done)) in finished
        .iter()
        .enumerate()
        .take(prefixes.len().saturating_sub(1))
    {
        let cancel = cancels[i].expect("every earlier request is cancelled");
        if *done <= cancel {
            finished_before_cancel += 1;
        } else {
            drains.push(ms(cancel, *done));
        }
    }
    let mut events: Vec<(Instant, i32)> = keystrokes
        .iter()
        .map(|&at| (at, 1))
        .chain(finished.iter().map(|(_, done)| (*done, -1)))
        .collect();
    events.sort();
    let max_in_flight = events
        .iter()
        .scan(0, |n, (_, delta)| {
            *n += delta;
            Some(*n)
        })
        .max()
        .unwrap_or(0);
    let (last, done) = finished.last().expect("a typed query");
    json!({
        "prefixes": prefixes.len(),
        "interval_ms": interval.as_millis() as u64,
        "last_keystroke_to_done_ms": ms(*keystrokes.last().unwrap(), *done),
        "cancelled": finished.iter().filter(|(o, _)| o.cancelled()).count(),
        "finished_before_cancel": finished_before_cancel,
        "drain_ms": drains,
        "drain_max_ms": drains.iter().copied().fold(0.0, f64::max),
        "max_in_flight": max_in_flight,
        "sequence": end.since(&start),
        "final": last.to_json(),
    })
}

/// Runs `f` while another thread repeats an exact count of `query`.
fn with_background<T>(engine: &SearchEngine, query: &str, f: impl FnOnce() -> T) -> (T, u64) {
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let background = scope.spawn(|| {
            let mut runs = 0;
            while !stop.load(Relaxed) {
                engine
                    .count_exact_with_status(
                        query.into(),
                        vec![],
                        false,
                        false,
                        None,
                        None, // measurement adapter: optional bold-only scope
                        None, // measurement adapter: optional line-range scope
                    )
                    .unwrap();
                runs += 1;
            }
            runs
        });
        let value = f();
        stop.store(true, Relaxed);
        (value, background.join().unwrap())
    })
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

// ---- The synthetic library: every scenario finds what it looks for. ----

const SYNTHETIC_TITLES: &[&str] = &["ערוך השולחן", "ספר א", "ספר ב", "ספר ג"];
const SYNTHETIC_LINES: usize = 700;
const SYNTHETIC_SENTENCES: &[&str] = &[
    "אמר רבי יוחנן שבת היא קודש",
    "מצות תפילין בכל יום ובתפילין של ראש",
    "וכן כיסוי של ברזל אסור לשתות בו",
    "על קידוש השם נאמר ונקדשתי",
    "קדוש השם בתוך בני ישראל ומקדשי השמות",
    "דבגמר דעת תליא מילתא דתחומין",
    "בְּרֵאשִׁית בָּרָא אֱלֹהִים את השמים",
    "דיני עירוב בשבת ובחול",
    "את האיש ואת הבית של המלך",
    "יום טוב ושבת שווים לענין זה",
    "שבת שלום ומבורך",
    "זמן קריאת שמע של שחרית",
];

fn synthetic_fixture(database: &Path) -> Vec<LibraryBookInput> {
    let mut connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE line(id INTEGER PRIMARY KEY,bookId INTEGER,lineIndex INTEGER,content TEXT);
             CREATE INDEX idx_line_book_index ON line(bookId,lineIndex);",
        )
        .unwrap();
    let transaction = connection.transaction().unwrap();
    {
        let mut insert = transaction
            .prepare("INSERT INTO line VALUES(?1,?2,?3,?4)")
            .unwrap();
        for book in 0..SYNTHETIC_TITLES.len() {
            for ordinal in 0..SYNTHETIC_LINES {
                let sentence = SYNTHETIC_SENTENCES[(ordinal + book) % SYNTHETIC_SENTENCES.len()];
                let content = match ordinal % 50 {
                    0 => format!("<h2>סימן {}</h2>", ordinal / 50 + 1),
                    // Identical lines across books, for IdenticalText grouping.
                    7 | 19 => sentence.to_string(),
                    _ => format!("{sentence} {ordinal}"),
                };
                insert
                    .execute(rusqlite::params![
                        book * SYNTHETIC_LINES + ordinal + 1,
                        book + 1,
                        ordinal,
                        content
                    ])
                    .unwrap();
            }
        }
    }
    transaction.commit().unwrap();
    SYNTHETIC_TITLES
        .iter()
        .enumerate()
        .map(|(book, title)| LibraryBookInput {
            source: LibraryBookSource::Library,
            attached_slug: None,
            book_id: (book + 1) as i64,
            db_title: None,
            title: title.to_string(),
            topics: format!("/ספרייה/{title}"),
            file_path: format!("id:{}", book + 1),
            extra_facets: None,
            text_storage: TextStorage::LibraryDb,
            source_hash: Some(7),
        })
        .collect()
}

/// The synthetic index, built once per process: the line source is process-wide.
fn synthetic() -> &'static (tempfile::TempDir, PathBuf) {
    static INDEX: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    INDEX.get_or_init(|| {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("source.db");
        let inputs = synthetic_fixture(&database);
        let index = root.path().join("index");
        std::fs::create_dir(&index).unwrap();
        configure_line_source(database.display().to_string()).unwrap();
        let mut engine = SearchEngine::new(index.to_str().unwrap());
        // One writer thread: the same documents in the same order in every process, so
        // equal-score ties break the same way across builds.
        engine.set_economy_indexing(true).unwrap();
        engine.open_index_writer().unwrap();
        let results = engine
            .add_library_books(inputs, &IndexingCancellationToken::new())
            .unwrap();
        assert!(results.iter().all(|r| r.error.is_none()), "{results:?}");
        engine.commit().unwrap();
        engine.close_index_writer();
        (root, index)
    })
}

fn synthetic_target() -> Target {
    let (_, index) = synthetic();
    Target {
        engine: SearchEngine::open_read_only(index.to_str().unwrap()).unwrap(),
        synthetic: true,
        library_db: None,
    }
}

fn real_target(index: &Path) -> Target {
    let library_db = std::env::var_os("OTZ_LIBRARY_DB").map(PathBuf::from);
    if let Some(db) = &library_db {
        configure_line_source(db.display().to_string()).unwrap();
    }
    let mut engine = SearchEngine::open_read_only(index.to_str().unwrap()).unwrap();
    if let Some(db) = std::env::var_os("OTZ_LEXICAL_DB") {
        assert!(engine.set_magic_dictionary_path(db.to_string_lossy().into_owned()));
    }
    Target {
        engine,
        synthetic: false,
        library_db,
    }
}

struct Sink(Option<std::fs::File>);

impl Sink {
    fn record(&mut self, value: Value) {
        if let Some(file) = &mut self.0 {
            serde_json::to_writer(&mut *file, &value).unwrap();
            writeln!(file).unwrap();
        }
    }
}

/// Every variant of one scenario: query-cold runs (caches released first), warm repeats,
/// runs beside a background query, and typed input. Returns the summary record.
fn measure_scenario(target: &Target, s: &Scenario, sink: &mut Sink, next_id: &mut u32) -> Value {
    let engine = &target.engine;
    let facets = book_facets(target, s);
    let runs = env_number("OTZ_RUNS", 20) as usize;
    let mut digests = BTreeMap::<String, (String, String, String)>::new();
    let mut variants: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    let mut sample = |variant: &'static str, run: usize, outcome: &Outcome, extra: Value| {
        let key = (
            outcome.digest.clone(),
            outcome.identity_digest.clone(),
            outcome.counts_digest.clone(),
        );
        if outcome.error.is_none() {
            digests.insert(format!("{key:?}"), key);
        }
        let mut record =
            json!({"kind": "sample", "scenario": s.id, "variant": variant, "run": run});
        record
            .as_object_mut()
            .unwrap()
            .extend(outcome.to_json().as_object().unwrap().clone());
        if !extra.is_null() {
            record["extra"] = extra;
        }
        sink.record(record.clone());
        variants.entry(variant).or_default().push(record);
    };
    for run in 0..runs {
        engine.release_memory();
        let outcome = execute(engine, s, &facets, &s.query, None);
        sample("cold", run, &outcome, Value::Null);
    }
    for run in 0..runs {
        let outcome = execute(engine, s, &facets, &s.query, None);
        sample("warm", run, &outcome, Value::Null);
    }
    if let Some(background) = &s.background_query {
        for run in 0..runs {
            engine.release_memory();
            let (outcome, background_runs) = with_background(engine, background, || {
                execute(engine, s, &facets, &s.query, None)
            });
            sample(
                "cold_with_background",
                run,
                &outcome,
                json!({"background_runs": background_runs}),
            );
        }
    }
    let mut typed = Vec::new();
    if s.typing && s.mode != Mode::Regex {
        let interval = Duration::from_millis(env_number("OTZ_TYPING_MS", 120));
        for run in 0..env_number("OTZ_TYPING_RUNS", 3) as usize {
            engine.release_memory();
            let record = typing(engine, s, &facets, interval, *next_id);
            *next_id += s.typed_prefixes().len() as u32;
            let final_digests = (
                record["final"]["digest"].as_str().unwrap_or("").to_string(),
                record["final"]["identity_digest"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                record["final"]["counts_digest"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            );
            let mut record =
                json!({"kind": "typing", "scenario": s.id, "run": run, "typing": record});
            record["final_matches_paste"] = json!(digests.values().any(|d| *d == final_digests));
            sink.record(record.clone());
            typed.push(record);
        }
    }
    let stat = |records: &[Value], pointer: &str| {
        let values: Vec<f64> = records
            .iter()
            .filter_map(|r| r.pointer(pointer)?.as_f64())
            .collect();
        perf_manifest::quantiles(&values)
    };
    let mut summary = serde_json::Map::new();
    for (variant, records) in &variants {
        let mut stages = serde_json::Map::new();
        for stage in ["page", "count", "books"] {
            if records[0]["stages"].get(stage).is_some() {
                stages.insert(
                    stage.into(),
                    json!({
                        "ms": stat(records, &format!("/stages/{stage}/ms")),
                        "cpu_ms": stat(records, &format!("/stages/{stage}/cpu_ms")),
                        "allocations": stat(records, &format!("/stages/{stage}/allocations")),
                    }),
                );
            }
        }
        summary.insert(
            variant.to_string(),
            json!({"total_ms": stat(records, "/total_ms"), "stages": stages,
                   "errors": records.iter().filter(|r| !r["error"].is_null()).count()}),
        );
    }
    if !typed.is_empty() {
        summary.insert(
            "typing".into(),
            json!({
                "last_keystroke_to_done_ms": stat(&typed, "/typing/last_keystroke_to_done_ms"),
                "drain_max_ms": stat(&typed, "/typing/drain_max_ms"),
                "max_in_flight": stat(&typed, "/typing/max_in_flight"),
                "sequence_cpu_ms": stat(&typed, "/typing/sequence/cpu_ms"),
                "final_matches_paste": typed.iter().all(|r| r["final_matches_paste"] == true),
            }),
        );
    }
    let first = &variants["cold"][0];
    let summary = json!({
        "kind": "summary", "scenario": s.id, "classes": s.classes, "source": s.source,
        "facets": facets, "hits": first["hits"], "total": first["total"],
        "truncated": first["truncated"], "books": first["books"],
        "digest": first["digest"], "identity_digest": first["identity_digest"],
        "counts_digest": first["counts_digest"],
        "deterministic": digests.len() <= 1, "variants": summary,
    });
    sink.record(summary.clone());
    summary
}

#[test]
#[ignore = "real-index measurement; run alone in release (see the module doc)"]
fn measure_regression_scenarios() {
    let started = Probe::now();
    let index = std::env::var_os("OTZ_INDEX").map(PathBuf::from);
    let target = match &index {
        Some(index) => real_target(index),
        None => synthetic_target(),
    };
    let index_path = index.unwrap_or_else(|| synthetic().1.clone());
    let out = std::env::var_os("OTZ_OUT").map_or_else(
        || PathBuf::from("regression_scenarios.jsonl"),
        PathBuf::from,
    );
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut sink = Sink(Some(std::fs::File::create(&out).unwrap()));
    let only: Option<Vec<String>> = std::env::var("OTZ_ONLY")
        .ok()
        .map(|v| v.split(',').map(|s| s.trim().to_string()).collect());
    let scenarios: Vec<Scenario> = load_scenarios()
        .into_iter()
        .filter(|s| only.as_ref().is_none_or(|only| only.contains(&s.id)))
        .collect();
    let engine = &target.engine;
    let scenario_file = std::env::var_os("OTZ_SCENARIOS").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/perf/regression_scenarios.json"),
        PathBuf::from,
    );
    let lexical_db = std::env::var_os("OTZ_LEXICAL_DB").map(PathBuf::from);
    // Hashing the databases reads them, so their hashes come after the measurements.
    let sources = |hashing| {
        json!({
            "library_db": target.library_db.as_deref().map(|p| perf_manifest::file_identity(p, hashing)),
            "lexical_db": lexical_db.as_deref().map(|p| perf_manifest::file_identity(p, hashing)),
            "scenarios": perf_manifest::file_identity(&scenario_file, Hashing::Full),
        })
    };
    sink.record(perf_manifest::manifest(
        "regression_scenarios",
        perf_manifest::index_identity(&index_path),
        sources(Hashing::Metadata),
        json!({
            "synthetic": target.synthetic,
            "documents": engine.get_document_count(),
            "segments": engine.get_segment_count().ok(),
            "search_snapshot": engine.search_snapshot(),
            "book_order_revision": engine.book_order_revision(),
            "magic_dictionary": engine.has_magic_dictionary(),
            "indexing": "none (read-only)",
            "runs": env_number("OTZ_RUNS", 20),
            "typing_runs": env_number("OTZ_TYPING_RUNS", 3),
            "typing_interval_ms": env_number("OTZ_TYPING_MS", 120),
        }),
        serde_json::to_value(&scenarios).unwrap(),
    ));
    let mut next_id = 1_000;
    for s in &scenarios {
        let summary = measure_scenario(&target, s, &mut sink, &mut next_id);
        let cold = &summary["variants"]["cold"]["total_ms"];
        let warm = &summary["variants"]["warm"]["total_ms"];
        println!(
            "{:<28} cold p50 {:>9.1} p95 {:>9.1}  warm p50 {:>8.1}  hits {:>5} total {:>9}  det {}",
            s.id,
            cold["p50"].as_f64().unwrap_or(f64::NAN),
            cold["p95"].as_f64().unwrap_or(f64::NAN),
            warm["p50"].as_f64().unwrap_or(f64::NAN),
            summary["hits"],
            summary["total"],
            summary["deterministic"],
        );
    }
    let end = Probe::now();
    sink.record(json!({"kind": "end", "elapsed": end.since(&started),
        "process": end.usage.to_json(), "sources": sources(Hashing::Edges)}));
    println!("records: {}", out.display());
}

#[test]
fn scenario_file_covers_every_axis_class() {
    let scenarios = load_scenarios();
    let mut ids: Vec<_> = scenarios.iter().map(|s| s.id.as_str()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), scenarios.len(), "scenario ids are unique");
    for class in [
        "user",
        "exact",
        "phrase",
        "fuzzy",
        "typo_partial",
        "prefix_suffix",
        "nikud",
        "negative",
        "regex_anchored",
        "regex_unanchored",
        "same_section",
        "hybrid",
        "rare",
        "common",
        "zero_hits",
        "very_broad",
    ] {
        assert!(
            scenarios
                .iter()
                .any(|s| s.classes.iter().any(|c| c == class)),
            "no scenario of class {class}"
        );
    }
    let sources: Vec<_> = scenarios
        .iter()
        .filter_map(|s| s.source.as_deref())
        .collect();
    for issue in ["otzaria#4498", "otzaria#1673", "otzaria#2509"] {
        assert!(sources.contains(&issue), "{issue} is missing");
    }
}

#[test]
fn options_expand_to_engine_word_keys() {
    let s: Scenario = serde_json::from_value(json!({
        "id": "x", "classes": [], "mode": "advanced", "query": "קידוש השם",
        "options": {"*": {"a": true}, "1": {"b": true}},
    }))
    .unwrap();
    let options = s.options_for("קידוש השם");
    assert_eq!(options["קידוש_0"], HashMap::from([("a".to_string(), true)]));
    assert_eq!(
        options["השם_1"],
        HashMap::from([("a".to_string(), true), ("b".to_string(), true)])
    );
    assert_eq!(s.typed_prefixes().len(), 8);
    assert_eq!(s.typed_prefixes().last().unwrap(), "קידוש השם");
}

/// The CI smoke: every scenario runs on the synthetic index, finds what it should, returns
/// the same results each time, and typed input ends with the pasted query's results.
#[test]
fn synthetic_scenarios_are_deterministic_and_typing_matches_paste() {
    let target = synthetic_target();
    let mut next_id = 1;
    for s in load_scenarios() {
        let facets = book_facets(&target, &s);
        let first = execute(&target.engine, &s, &facets, &s.query, None);
        assert!(first.error.is_none(), "{}: {:?}", s.id, first.error);
        let zero = s.classes.iter().any(|c| c == "zero_hits");
        let found = first.total.map_or(first.hits as u32, |t| t);
        assert_eq!(found == 0, zero, "{}: total {found}", s.id);
        target.engine.release_memory();
        let again = execute(&target.engine, &s, &facets, &s.query, None);
        assert_eq!(
            (&again.digest, &again.counts_digest, again.truncated),
            (&first.digest, &first.counts_digest, first.truncated),
            "{}: results differ between runs",
            s.id
        );
        if s.typing {
            let record = typing(
                &target.engine,
                &s,
                &facets,
                Duration::from_millis(1),
                next_id,
            );
            next_id += s.typed_prefixes().len() as u32;
            assert_eq!(record["final"]["error"], Value::Null, "{}", s.id);
            assert_eq!(record["final"]["digest"], first.digest.as_str(), "{}", s.id);
            assert_eq!(
                record["final"]["counts_digest"],
                first.counts_digest.as_str(),
                "{}",
                s.id
            );
        }
    }
}

#[test]
fn background_query_runs_beside_the_scenario() {
    let target = synthetic_target();
    let s = load_scenarios()
        .into_iter()
        .find(|s| s.background_query.is_some())
        .expect("a scenario with a background query");
    let alone = execute(&target.engine, &s, &[], &s.query, None);
    let (beside, runs) = with_background(
        &target.engine,
        s.background_query.as_deref().unwrap(),
        || {
            std::thread::sleep(Duration::from_millis(20));
            execute(&target.engine, &s, &[], &s.query, None)
        },
    );
    assert!(runs > 0);
    assert_eq!(beside.digest, alone.digest);
}
