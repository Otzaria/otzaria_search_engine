//! Opt-in public-API indexing and search benchmarks. The comparison tool drops only the
//! arguments marked `measurement adapter` for a base predating them; everything a sample
//! needs is in this file, which the tool copies into the base checkout.

use search_engine::api::library_indexing::{
    IndexingCancellationToken, LibraryBookInput, LibraryBookSource, LibraryBookStatus,
};
use search_engine::api::search_engine::{
    check_index_compatibility, configure_line_source, ResultGrouping, ResultsOrder, SearchEngine,
    SearchResult, SearchScope, TextStorage, UserRegexCancellationToken,
};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

/// The exact-search calls of every benchmark here.
struct Search<'a>(&'a SearchEngine);

impl Search<'_> {
    fn exact(
        &self,
        query: &str,
        limit: u32,
        offset: u32,
        order: ResultsOrder,
        grouping: Option<ResultGrouping>,
    ) -> Vec<SearchResult> {
        self.0
            .search_exact(
                query.into(),
                vec![],
                limit,
                offset,
                order,
                false,
                false,
                grouping,
                None,
                None, // measurement adapter: optional bold-only scope
                None, // measurement adapter: optional line-range scope
            )
            .unwrap()
    }
}

/// User plus system CPU seconds of this process; `None` where it is not reported.
#[cfg(all(unix, target_pointer_width = "64"))]
fn cpu_seconds() -> Option<f64> {
    #[cfg(target_os = "macos")]
    type Micros = i32;
    #[cfg(not(target_os = "macos"))]
    type Micros = i64;
    #[repr(C)]
    struct Timeval {
        seconds: i64,
        micros: Micros,
    }
    #[repr(C)]
    struct Rusage {
        user: Timeval,
        system: Timeval,
        rest: [i64; 14],
    }
    extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    // SAFETY: `Rusage` matches `struct rusage` on 64-bit Linux and macOS; 0 is RUSAGE_SELF.
    let mut usage: Rusage = unsafe { std::mem::zeroed() };
    (unsafe { getrusage(0, &mut usage) } == 0).then(|| {
        let seconds = |t: &Timeval| t.seconds as f64 + t.micros as f64 / 1e6;
        seconds(&usage.user) + seconds(&usage.system)
    })
}

#[cfg(windows)]
fn cpu_seconds() -> Option<f64> {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            process: isize,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    // SAFETY: the pseudo-handle of this process and out-pointers of the documented type.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        ) != 0
    };
    let ticks = |t: &FileTime| ((u64::from(t.high) << 32) | u64::from(t.low)) as f64 / 1e7;
    ok.then(|| ticks(&kernel) + ticks(&user))
}

#[cfg(not(any(all(unix, target_pointer_width = "64"), windows)))]
fn cpu_seconds() -> Option<f64> {
    None
}

fn cpu_since(start: Option<f64>) -> Option<f64> {
    Some(cpu_seconds()? - start?)
}

fn with_notes() -> bool {
    std::env::var_os("OTZARIA_BENCH_NOTES").is_some()
}

fn fixture(path: &std::path::Path, books: usize, lines: usize) -> Vec<LibraryBookInput> {
    let mut connection = rusqlite::Connection::open(path).unwrap();
    connection.execute_batch("CREATE TABLE line(id INTEGER PRIMARY KEY,bookId INTEGER,lineIndex INTEGER,content TEXT); CREATE INDEX idx_line_book_index ON line(bookId,lineIndex);").unwrap();
    let transaction = connection.transaction().unwrap();
    let phrase = "שורה עם טקסט מקורי ארוך מספיק לבדיקת הכנת מסמכים וגבולות התקציב ";
    let text = if with_notes() {
        format!("{phrase}<sup class=\"footnote-marker\">א</sup><i class=\"footnote\">{phrase}</i>")
            .repeat(4)
    } else {
        phrase.repeat(8)
    };
    {
        let mut insert = transaction
            .prepare("INSERT INTO line VALUES(?1,?2,?3,?4)")
            .unwrap();
        for book in 0..books {
            for ordinal in 0..lines {
                let content = match ordinal % 257 {
                    0 => format!("<h2>פרק {ordinal}</h2>"),
                    1 => "קטן מאד".into(),
                    _ => format!("{text} {ordinal}"),
                };
                insert
                    .execute(rusqlite::params![
                        book * lines + ordinal + 1,
                        book + 1,
                        ordinal,
                        content
                    ])
                    .unwrap();
            }
        }
    }
    transaction.commit().unwrap();
    (0..books)
        .map(|book| LibraryBookInput {
            source: LibraryBookSource::Library,
            attached_slug: None,
            book_id: (book + 1) as i64,
            db_title: None,
            title: "בדיקת תקציב".into(),
            topics: format!("/ספרייה/{}", book + 1),
            file_path: format!("id:{}", book + 1),
            extra_facets: Some(vec!["/author/x".into()]),
            // Exercise stored provenance and snippet painting, as well as the
            // existing plain LibraryDb workload. Copy this fixture to each ref.
            text_storage: if with_notes() {
                TextStorage::InIndex
            } else {
                TextStorage::LibraryDb
            },
            source_hash: Some(71),
        })
        .collect()
}

#[test]
#[ignore = "synthetic throughput comparison; run alone in release"]
fn measure_indexing_throughput() {
    let economy = std::env::var_os("OTZARIA_BENCH_ECONOMY").is_some();
    for (name, books, lines) in [("medium", 4, 12_000), ("large", 1, 80_000)] {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("source.db");
        let inputs = fixture(&database, books, lines);
        let index = root.path().join("index");
        std::fs::create_dir(&index).unwrap();
        configure_line_source(database.to_str().unwrap().into()).unwrap();
        let mut engine = SearchEngine::new(index.to_str().unwrap());
        engine.set_bulk_indexing(true).unwrap();
        engine.set_economy_indexing(economy).unwrap();
        engine.open_index_writer().unwrap();
        let started = Instant::now();
        let results = engine
            .add_library_books(inputs, &IndexingCancellationToken::new())
            .unwrap();
        let add_ms = started.elapsed().as_secs_f64() * 1000.0;
        engine.commit().unwrap();
        let committed_ms = started.elapsed().as_secs_f64() * 1000.0;
        engine.optimize().unwrap();
        let total_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(engine.get_document_count(), (books * lines) as u64);
        assert!(results
            .iter()
            .all(|result| result.status == LibraryBookStatus::Indexed));
        let stamps: Vec<_> = results
            .iter()
            .map(|result| {
                (
                    result.docs,
                    result.content_hash,
                    result.text_hash,
                    result.metadata_hash,
                    result.source_hash,
                )
            })
            .collect();
        println!(
            "OTZARIA_BENCH {}",
            serde_json::json!({"fixture":name,"economy":economy,"books":books,"docs":books*lines,"add_ms":add_ms,"commit_ms":committed_ms,"total_ms":total_ms,"stamps":stamps})
        );
    }
}

/// Nearest rank, as the Windows corpus harness reports it: p95 needs 20 samples and p99
/// 100, else there is no tail to report.
fn percentile(samples: &mut [f64], percentile: f64) -> Option<f64> {
    let minimum = if percentile >= 0.99 {
        100
    } else if percentile >= 0.95 {
        20
    } else {
        1
    };
    if samples.len() < minimum {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    let rank = (samples.len() as f64 * percentile).ceil() as usize;
    Some(samples[rank.clamp(1, samples.len()) - 1])
}

fn process_memory_kib(field: &str) -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| {
            line.strip_prefix(field)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

#[test]
#[ignore = "concurrent search/indexing comparison; run alone in release on each revision"]
fn measure_search_during_indexing() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let lines = std::env::var("OTZARIA_BENCH_LINES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3_000);
    let economy = std::env::var_os("OTZARIA_BENCH_ECONOMY").is_some();
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("source.db");
    let mut inputs = fixture(&database, 9, lines);
    let index = root.path().join("index");
    std::fs::create_dir(&index).unwrap();
    configure_line_source(database.to_str().unwrap().into()).unwrap();
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    engine.set_economy_indexing(economy).unwrap();
    engine.set_bulk_indexing(true).unwrap();
    engine.open_index_writer().unwrap();
    let seed = inputs.remove(0);
    engine
        .add_library_books(vec![seed], &IndexingCancellationToken::new())
        .unwrap();
    engine.commit().unwrap();
    let search = || {
        Search(&engine)
            .exact("טקסט", 10, 0, ResultsOrder::Catalogue, None)
            .into_iter()
            .map(|hit| hit.id)
            .collect::<Vec<_>>()
    };
    let expected = search();
    assert_eq!(expected.len(), 10);
    let mut idle_samples = Vec::new();
    for _ in 0..30 {
        let started = Instant::now();
        assert_eq!(search(), expected);
        idle_samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    search_engine::indexing_diagnostics::reset();
    let rss_before_kib = process_memory_kib("VmRSS:");
    let done = AtomicBool::new(false);
    let mut search_samples = Vec::new();
    let started = Instant::now();
    let cpu_start = cpu_seconds();
    let results = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let result = engine.add_library_books(inputs, &IndexingCancellationToken::new());
            done.store(true, Ordering::Release);
            result.unwrap()
        });
        while !done.load(Ordering::Acquire) {
            let started = Instant::now();
            assert_eq!(
                search(),
                expected,
                "committed search snapshot changed during indexing"
            );
            search_samples.push(started.elapsed().as_secs_f64() * 1000.0);
            std::thread::sleep(Duration::from_millis(10));
        }
        worker.join().unwrap()
    });
    let add_ms = started.elapsed().as_secs_f64() * 1000.0;
    let add_cpu_seconds = cpu_since(cpu_start);
    assert!(
        !search_samples.is_empty(),
        "no search overlapped the fixture; increase OTZARIA_BENCH_LINES"
    );
    assert!(results
        .iter()
        .all(|result| result.status == LibraryBookStatus::Indexed));
    // The writer's commit and the reader's reload: one public call.
    let commit_started = Instant::now();
    let commit_cpu = cpu_seconds();
    engine.commit().unwrap();
    let commit_ms = commit_started.elapsed().as_secs_f64() * 1000.0;
    let commit_cpu_seconds = cpu_since(commit_cpu);
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let cpu_total_seconds = cpu_since(cpu_start);
    let first_started = Instant::now();
    Search(&engine).exact("טקסט", 10, 0, ResultsOrder::Catalogue, None);
    let first_search_after_commit_ms = first_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(engine.get_document_count(), (9 * lines) as u64);
    let metrics = search_engine::indexing_diagnostics::snapshot();
    let stamps: Vec<_> = results
        .iter()
        .map(|r| (r.docs, r.content_hash, r.text_hash, r.metadata_hash))
        .collect();
    println!(
        "OTZARIA_RESPONSIVENESS {}",
        serde_json::json!({
            "query_workload": "repeated exact query with warm search caches",
            "notes": with_notes(),
            "schema_version": check_index_compatibility(index.to_string_lossy().into_owned()).found_schema_version,
            "economy": economy, "cpus": std::thread::available_parallelism().map(|n|n.get()).ok(),
            "indexed_docs":8*lines, "search_samples":search_samples.len(),
            "search_idle_p95_ms":percentile(&mut idle_samples, 0.95),
            "search_during_p50_ms":percentile(&mut search_samples, 0.50),
            "search_during_p95_ms":percentile(&mut search_samples, 0.95),
            "search_during_p99_ms":percentile(&mut search_samples, 0.99),
            "add_ms":add_ms, "enqueue_ms":add_ms, "commit_ms":commit_ms, "total_ms":total_ms,
            "first_search_after_commit_ms":first_search_after_commit_ms,
            "docs_per_sec":(8*lines) as f64 / (total_ms/1000.0),
            "add_cpu_seconds":add_cpu_seconds, "commit_cpu_seconds":commit_cpu_seconds,
            "cpu_seconds":cpu_total_seconds,
            "rss_before_kib":rss_before_kib, "peak_rss_kib":process_memory_kib("VmHWM:"),
            "peak_buffered_bytes":metrics.peak_buffered_bytes,"spilled_bytes":metrics.spilled_bytes,
            "diagnostics":format!("{metrics:?}"), "stamps": stamps,
        })
    );
}

const MATRIX_WORDS: &[&str] = &[
    "אמר",
    "רבי",
    "שבת",
    "תורה",
    "ספר",
    "דבר",
    "יום",
    "בית",
    "מלך",
    "עולם",
    "לב",
    "דין",
    "הלכה",
    "מצוה",
    "ברכה",
    "תפילה",
    "שמים",
    "ארץ",
    "אדם",
    "חכם",
    "תלמיד",
    "רב",
    "מים",
    "אש",
    "זמן",
    "מקום",
    "שנה",
    "חודש",
    "לילה",
    "בוקר",
    "דרך",
    "שלום",
    "אמת",
    "חסד",
    "צדק",
    "כבוד",
    "עבודה",
    "גדול",
    "קטנה",
    "חדש",
    "ישן",
    "ראשון",
    "אחרון",
    "פרשה",
    "פסוק",
    "משנה",
    "גמרא",
];

/// The search matrix's library: lines of varied length and word frequency, so relevance
/// scores differ, with a phrase in some lines and a word in one line of 1499.
fn matrix_fixture(path: &std::path::Path, books: usize, lines: usize) -> Vec<LibraryBookInput> {
    let mut connection = rusqlite::Connection::open(path).unwrap();
    connection.execute_batch("CREATE TABLE line(id INTEGER PRIMARY KEY,bookId INTEGER,lineIndex INTEGER,content TEXT); CREATE INDEX idx_line_book_index ON line(bookId,lineIndex);").unwrap();
    let transaction = connection.transaction().unwrap();
    {
        let mut insert = transaction
            .prepare("INSERT INTO line VALUES(?1,?2,?3,?4)")
            .unwrap();
        for book in 0..books {
            for ordinal in 0..lines {
                // A fixed linear congruential sequence per line: the same text every run.
                let mut state = ((book * lines + ordinal) as u64)
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let mut next = |bound: u64| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    (state >> 33) % bound
                };
                let content = match ordinal % 257 {
                    0 => format!("<h2>פרק {ordinal}</h2>"),
                    1 => "קטן מאד".into(),
                    _ => {
                        let mut words: Vec<&str> = (0..4 + next(14))
                            .map(|_| {
                                // Skewed toward the first words, as natural text is.
                                let u = next(1000) as usize;
                                MATRIX_WORDS[u * u * MATRIX_WORDS.len() / 1_000_000]
                            })
                            .collect();
                        for _ in 0..next(3) {
                            words.insert(next(words.len() as u64) as usize, "טקסט");
                        }
                        if next(7) == 0 {
                            words.extend(["טקסט", "מקורי"]);
                        }
                        if next(11) == 0 {
                            words.extend(["מקורי", "ארוך"]);
                        }
                        if ordinal % 1499 == 700 {
                            words.push("נדירה");
                        }
                        words.join(" ")
                    }
                };
                insert
                    .execute(rusqlite::params![
                        book * lines + ordinal + 1,
                        book + 1,
                        ordinal,
                        content
                    ])
                    .unwrap();
            }
        }
    }
    transaction.commit().unwrap();
    (0..books)
        .map(|book| LibraryBookInput {
            source: LibraryBookSource::Library,
            attached_slug: None,
            book_id: (book + 1) as i64,
            db_title: None,
            title: format!("ספר {}", book + 1),
            topics: format!("/ספרייה/{}", book + 1),
            file_path: format!("id:{}", book + 1),
            extra_facets: None,
            text_storage: TextStorage::LibraryDb,
            source_hash: Some(71),
        })
        .collect()
}

/// What one search returned, as the matrix compares it across revisions.
struct Answer {
    hits: usize,
    total: Option<u32>,
    truncated: bool,
    digest: u64,
}

fn answer(results: &[SearchResult]) -> Answer {
    let mut digest = DefaultHasher::new();
    for r in results {
        (r.id, &r.file_path, r.segment, &r.text, r.merged_count).hash(&mut digest);
        for s in &r.merged {
            (s.id, &s.file_path, s.segment).hash(&mut digest);
        }
    }
    Answer {
        hits: results.len(),
        total: None,
        truncated: false,
        digest: digest.finish(),
    }
}

fn counted(total: u32, truncated: bool, books: &HashMap<String, u32>) -> Answer {
    let mut books: Vec<_> = books.iter().collect();
    books.sort();
    let mut digest = DefaultHasher::new();
    (total, truncated, books).hash(&mut digest);
    Answer {
        hits: 0,
        total: Some(total),
        truncated,
        digest: digest.finish(),
    }
}

fn advanced(
    engine: &SearchEngine,
    query: &str,
    options: &[&str],
    scope: SearchScope,
) -> Vec<SearchResult> {
    let options = query
        .split_whitespace()
        .enumerate()
        .map(|(i, word)| {
            let enabled = options.iter().map(|o| (o.to_string(), true)).collect();
            (format!("{word}_{i}"), enabled)
        })
        .collect();
    engine
        .search_advanced(
            query.into(),
            String::new(),
            vec![],
            100,
            0,
            0,
            0,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            options,
            HashMap::new(),
            ResultsOrder::Catalogue,
            false,
            false,
            scope,
            SearchScope::WordDistance,
            None,
            None,
            None,
            None,
            None,
            None, // measurement adapter: optional bold-only scope
            None, // measurement adapter: optional line-range scope
        )
        .unwrap()
}

/// A fixed workload per query class with result digests: the tool fails a pull request when
/// a digest differs between base and head, and only reports the timings. Each class runs
/// `OTZARIA_BENCH_SEARCH_RUNS` (10) times query-cold (caches released) and as many warm.
#[test]
#[ignore = "deterministic search matrix; run alone in release on each revision"]
fn measure_search_matrix() {
    let lines = std::env::var("OTZARIA_BENCH_LINES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3_000);
    let runs = std::env::var("OTZARIA_BENCH_SEARCH_RUNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10usize);
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("source.db");
    let inputs = matrix_fixture(&database, 4, lines);
    let index = root.path().join("index");
    std::fs::create_dir(&index).unwrap();
    configure_line_source(database.to_str().unwrap().into()).unwrap();
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    // One writer thread: the same document order in every process and revision, so
    // equal-score ties break the same way and digests compare.
    engine.set_economy_indexing(true).unwrap();
    engine.open_index_writer().unwrap();
    engine
        .add_library_books(inputs, &IndexingCancellationToken::new())
        .unwrap();
    engine.commit().unwrap();
    engine.optimize().unwrap();
    let engine = &engine;
    let exact = Search(engine);
    let regex = |raw: &str| {
        let token = UserRegexCancellationToken::new();
        let count = engine
            .count_user_regex(
                raw.into(),
                vec![],
                &token,
                None, // measurement adapter: optional bold-only scope
                None, // measurement adapter: optional line-range scope
            )
            .unwrap();
        let books = engine
            .count_by_book_user_regex(
                raw.into(),
                vec![],
                &token,
                None, // measurement adapter: optional bold-only scope
                None, // measurement adapter: optional line-range scope
            )
            .unwrap();
        counted(count.count, count.truncated, &books.counts)
    };
    type Class<'a> = (&'static str, Box<dyn Fn() -> Answer + 'a>);
    let classes: Vec<Class> = vec![
        (
            "exact_common",
            Box::new(|| answer(&exact.exact("טקסט", 100, 0, ResultsOrder::Catalogue, None))),
        ),
        (
            "exact_relevance",
            Box::new(|| answer(&exact.exact("טקסט", 100, 0, ResultsOrder::Relevance, None))),
        ),
        (
            "exact_rare",
            Box::new(|| answer(&exact.exact("נדירה", 100, 0, ResultsOrder::Catalogue, None))),
        ),
        (
            "exact_zero",
            Box::new(|| {
                answer(&exact.exact("קסנופוליטיקה", 100, 0, ResultsOrder::Catalogue, None))
            }),
        ),
        (
            "phrase",
            Box::new(|| answer(&exact.exact("טקסט מקורי", 100, 0, ResultsOrder::Catalogue, None))),
        ),
        (
            "deep_page",
            Box::new(|| answer(&exact.exact("טקסט", 100, 5_000, ResultsOrder::Catalogue, None))),
        ),
        (
            "grouped_section",
            Box::new(|| {
                answer(&exact.exact(
                    "טקסט",
                    100,
                    0,
                    ResultsOrder::Catalogue,
                    Some(ResultGrouping::SameSection),
                ))
            }),
        ),
        (
            "fuzzy",
            Box::new(|| {
                answer(
                    &engine
                        .search_fuzzy(
                            "טקסת".into(),
                            vec![],
                            100,
                            0,
                            1,
                            ResultsOrder::Catalogue,
                            false,
                            false,
                            None,
                            None,
                            None, // measurement adapter: optional bold-only scope
                            None, // measurement adapter: optional line-range scope
                        )
                        .unwrap(),
                )
            }),
        ),
        (
            "advanced_partial",
            Box::new(|| {
                answer(&advanced(
                    engine,
                    "מקור",
                    &["חלק ממילה"],
                    SearchScope::WordDistance,
                ))
            }),
        ),
        (
            "same_section",
            Box::new(|| answer(&advanced(engine, "פרק קטן", &[], SearchScope::SameSection))),
        ),
        (
            "counts",
            Box::new(|| {
                let count = engine
                    .count_exact_with_status(
                        "טקסט".into(),
                        vec![],
                        false,
                        false,
                        None,
                        None, // measurement adapter: optional bold-only scope
                        None, // measurement adapter: optional line-range scope
                    )
                    .unwrap();
                let books = engine
                    .count_by_book_exact_with_status(
                        "טקסט".into(),
                        vec![],
                        false,
                        false,
                        None,
                        None, // measurement adapter: optional bold-only scope
                        None, // measurement adapter: optional line-range scope
                    )
                    .unwrap();
                counted(
                    count.count,
                    count.truncated || books.truncated,
                    &books.counts,
                )
            }),
        ),
        ("regex_anchored", Box::new(|| regex("/^קטן/"))),
        ("regex_unanchored", Box::new(|| regex("/מקורי ארוך/"))),
    ];
    let mut seen = HashMap::new();
    for (class, run) in &classes {
        for variant in ["cold", "warm"] {
            let mut samples = Vec::with_capacity(runs);
            let mut cpu_ms = Vec::with_capacity(runs);
            let mut first: Option<Answer> = None;
            for _ in 0..runs {
                if variant == "cold" {
                    engine.release_memory();
                }
                let cpu = cpu_seconds();
                let started = Instant::now();
                let result = run();
                samples.push(started.elapsed().as_secs_f64() * 1000.0);
                cpu_ms.extend(cpu_since(cpu).map(|s| s * 1000.0));
                match &first {
                    Some(first) => assert!(
                        (first.digest, first.total) == (result.digest, result.total),
                        "{class}: results changed between runs"
                    ),
                    None => first = Some(result),
                }
            }
            let first = first.expect("at least one run");
            seen.insert(*class, (first.digest, first.hits));
            let mut sorted = samples.clone();
            println!(
                "OTZARIA_SEARCH_SAMPLE {}",
                serde_json::json!({
                    "class": class, "variant": variant, "n": samples.len(),
                    "samples_ms": samples, "cpu_ms": cpu_ms,
                    "p50_ms": percentile(&mut sorted, 0.50), "p95_ms": percentile(&mut sorted, 0.95),
                    "hits": first.hits, "total": first.total, "truncated": first.truncated,
                    "digest": format!("{:016x}", first.digest),
                    "docs": 4 * lines,
                })
            );
        }
    }
    // The workload measures content, not tie-breaking: scores order differently from the
    // catalogue, and the rare word stays well under a page.
    assert_ne!(seen["exact_relevance"].0, seen["exact_common"].0);
    assert!(
        (1..100).contains(&seen["exact_rare"].1),
        "{:?}",
        seen["exact_rare"]
    );
}
