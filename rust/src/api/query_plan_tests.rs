//! The SameSection pre-pass, the advanced plan cache and the phrase census at its
//! ceiling, end to end.

use super::*;
use std::collections::BTreeSet;
use tempfile::TempDir;

const RARE: &str = "זקנה";
const MEDIUM: &str = "פרחים";
const COMMON: [&str; 2] = ["שמשון", "כוכבים"];
const FILLER: &str = "סתמית";

/// A deterministic pseudo-random sequence (no `rand` dependency).
fn lcg(seed: u64) -> impl Iterator<Item = u64> {
    let mut state = seed;
    std::iter::repeat_with(move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state >> 33
    })
}

/// One book as written: its catalogue order, topic and lines (`None` for a heading).
struct Book {
    order: u32,
    topic: &'static str,
    lines: Vec<Option<Vec<&'static str>>>,
}

impl Book {
    fn text(&self) -> String {
        let mut text = String::from("<h1>ספר</h1>");
        let mut heading = 0;
        for line in &self.lines {
            text.push('\n');
            match line {
                None => {
                    heading += 1;
                    text.push_str(&format!("<h2>פרק {heading}</h2>"));
                }
                Some(words) => text.push_str(&words.join(" ")),
            }
        }
        text
    }

    fn id(&self, line: usize) -> u64 {
        // The `<h1>` is line 0; ids are ((order + 1) << 32) + line + 1.
        ((u64::from(self.order) + 1) << 32) + line as u64 + 2
    }
}

/// Many books, one segment each: a rare word in a few sections, common words in most.
fn section_library() -> (SearchEngine, TempDir, Vec<Book>) {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine
        .writer_mut()
        .unwrap()
        .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    let mut rng = lcg(11);
    let mut books = Vec::new();
    for order in 0..12u32 {
        let mut lines = Vec::new();
        for _ in 0..8 {
            lines.push(None);
            for _ in 0..(1 + rng.next().unwrap() % 4) {
                let mut words = vec![FILLER];
                let roll = rng.next().unwrap() % 100;
                if roll < 3 {
                    words.push(RARE);
                }
                if roll.is_multiple_of(7) {
                    words.push(MEDIUM);
                }
                for word in COMMON {
                    if rng.next().unwrap() % 100 < 45 {
                        words.push(word);
                    }
                }
                lines.push(Some(words));
            }
        }
        let book = Book {
            order,
            topic: if order % 3 == 0 { "/other" } else { "/root" },
            lines,
        };
        engine
            .add_text_book_placed(
                format!("ספר {order}"),
                book.topic.into(),
                format!("/books/{order}.txt"),
                order,
                0,
                book.text(),
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        books.push(book);
    }
    (engine, dir, books)
}

/// The lines carrying a query word inside a section holding `min` of the distinct words.
fn expected(books: &[Book], words: &[&str], min: usize, topic: Option<&str>) -> BTreeSet<u64> {
    let distinct: BTreeSet<&str> = words.iter().copied().collect();
    let mut ids = BTreeSet::new();
    for book in books.iter().filter(|b| topic.is_none_or(|t| b.topic == t)) {
        let mut start = 0;
        while start < book.lines.len() {
            let end = (start + 1..book.lines.len())
                .find(|&i| book.lines[i].is_none())
                .unwrap_or(book.lines.len());
            let has = |line: &Option<Vec<&str>>, word: &str| {
                line.as_ref().is_some_and(|l| l.contains(&word))
            };
            let held = distinct
                .iter()
                .filter(|w| book.lines[start..end].iter().any(|l| has(l, w)))
                .count();
            if held >= min {
                for line in start..end {
                    if distinct.iter().any(|w| has(&book.lines[line], w)) {
                        ids.insert(book.id(line));
                    }
                }
            }
            start = end;
        }
    }
    ids
}

fn section_search(
    engine: &SearchEngine,
    query: &str,
    facets: &[&str],
    mode: WordMatchMode,
    count: Option<u32>,
) -> (BTreeSet<u64>, u32) {
    let facets: Vec<String> = facets.iter().map(|f| f.to_string()).collect();
    let page = engine
        .search_and_count_advanced(
            query.into(),
            String::new(),
            facets,
            10_000,
            0,
            0,
            0,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            ResultsOrder::Catalogue,
            false,
            false,
            SearchScope::SameSection,
            SearchScope::SameSection,
            None,
            Some(mode),
            count,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(!page.truncated);
    (
        page.results.iter().map(|r| r.id).collect(),
        page.total_count,
    )
}

#[test]
fn section_pre_pass_matches_a_brute_force_oracle_over_many_segments() {
    let (engine, _dir, books) = section_library();
    assert!(engine.index_reader.searcher().segment_readers().len() >= 12);
    let queries: [&[&str]; 4] = [
        &[RARE, COMMON[0], COMMON[1]],
        &[COMMON[1], MEDIUM, RARE, COMMON[0]],
        &[COMMON[0], RARE, COMMON[0]],
        &[MEDIUM, COMMON[1]],
    ];
    // (label, count): All, MostWords, AtLeast(2), AtLeast(3), AnyWord.
    let modes = [
        ("all", None),
        ("most", None),
        ("least", Some(2)),
        ("least", Some(3)),
        ("any", None),
    ];
    let mode_of = |label: &str| match label {
        "all" => WordMatchMode::All,
        "most" => WordMatchMode::MostWords,
        "least" => WordMatchMode::AtLeast,
        _ => WordMatchMode::AnyWord,
    };
    for words in queries {
        let distinct = words.iter().collect::<BTreeSet<_>>().len();
        for (mode, count) in modes {
            let min = match mode {
                "all" => distinct,
                "most" => distinct / 2 + 1,
                "least" => count.unwrap() as usize,
                _ => 1,
            }
            .min(distinct);
            for topic in [None, Some("/root")] {
                let facets: Vec<&str> = topic.into_iter().collect();
                let want = expected(&books, words, min, topic);
                // Every word order gives the same lines.
                for rotation in 0..words.len() {
                    let mut ordered = words.to_vec();
                    ordered.rotate_left(rotation);
                    let (got, total) =
                        section_search(&engine, &ordered.join(" "), &facets, mode_of(mode), count);
                    assert_eq!(got, want, "{ordered:?} {mode:?} {count:?} {topic:?}");
                    assert_eq!(total as usize, want.len());
                }
            }
        }
    }
    // The fixture does exercise both outcomes.
    assert!(!expected(&books, &[RARE, COMMON[0], COMMON[1]], 3, None).is_empty());
    assert!(expected(&books, &[RARE, MEDIUM, COMMON[0], COMMON[1]], 4, None).len() < 40);
}

#[test]
fn section_pre_pass_scans_the_rarest_word_first() {
    let (engine, _dir, books) = section_library();
    let words = [COMMON[0], COMMON[1], RARE];
    crate::section_scope::stats::take();
    let (got, _) = section_search(&engine, &words.join(" "), &[], WordMatchMode::All, None);
    assert_eq!(got, expected(&books, &words, 3, None));
    let (scans, peak) = crate::section_scope::stats::take();
    assert_eq!(scans, 3);
    let rare_sections = books
        .iter()
        .flat_map(|b| {
            let mut section = 0;
            b.lines.iter().filter_map(move |line| match line {
                None => {
                    section += 1;
                    None
                }
                Some(words) => words.contains(&RARE).then_some((b.order, section)),
            })
        })
        .collect::<BTreeSet<_>>()
        .len();
    // Never more than the rare word's sections, held twice while filtering by them.
    assert!(peak <= 2 * rare_sections, "{peak} > 2 × {rare_sections}");
}

/// Every parameter of the advanced API, owned, so a test can change one at a time.
#[derive(Clone)]
struct Advanced {
    query: String,
    negative_query: String,
    facets: Vec<String>,
    distance: u32,
    negative_distance: u32,
    custom_spacing: HashMap<String, String>,
    negative_custom_spacing: HashMap<String, String>,
    alternative_words: HashMap<u32, Vec<String>>,
    negative_alternative_words: HashMap<u32, Vec<String>>,
    search_options: HashMap<String, HashMap<String, bool>>,
    negative_search_options: HashMap<String, HashMap<String, bool>>,
    match_nikud: bool,
    match_taamim: bool,
    scope: u8,
    negative_scope: u8,
    word_match_mode: Option<u8>,
    word_match_count: Option<u32>,
    any_order: Option<bool>,
    bold_only: Option<bool>,
    line_ranges: Option<Vec<(String, u32, u32)>>,
}

fn scope(tag: u8) -> SearchScope {
    match tag {
        0 => SearchScope::WordDistance,
        1 => SearchScope::SameParagraph,
        _ => SearchScope::SameSection,
    }
}

fn mode(tag: Option<u8>) -> Option<WordMatchMode> {
    tag.map(|tag| match tag {
        0 => WordMatchMode::All,
        1 => WordMatchMode::MostWords,
        2 => WordMatchMode::AtLeast,
        _ => WordMatchMode::AnyWord,
    })
}

impl Advanced {
    fn section() -> Self {
        Self {
            query: format!("{RARE} {} {}", COMMON[0], COMMON[1]),
            negative_query: String::new(),
            facets: Vec::new(),
            distance: 0,
            negative_distance: 0,
            custom_spacing: HashMap::new(),
            negative_custom_spacing: HashMap::new(),
            alternative_words: HashMap::new(),
            negative_alternative_words: HashMap::new(),
            search_options: HashMap::new(),
            negative_search_options: HashMap::new(),
            match_nikud: false,
            match_taamim: false,
            scope: 2,
            negative_scope: 2,
            word_match_mode: Some(2),
            word_match_count: Some(2),
            any_order: None,
            bold_only: None,
            line_ranges: None,
        }
    }

    fn ranges(&self) -> Option<Vec<BookLineRange>> {
        self.line_ranges.as_ref().map(|ranges| {
            ranges
                .iter()
                .map(|(path, start, end)| BookLineRange {
                    file_path: path.clone(),
                    start: *start,
                    end: Some(*end),
                })
                .collect()
        })
    }

    fn page(&self, engine: &SearchEngine, offset: u32, order: ResultsOrder) -> SearchPageResult {
        let p = self.clone();
        engine
            .search_and_count_advanced(
                p.query,
                p.negative_query,
                p.facets,
                5,
                offset,
                p.distance,
                p.negative_distance,
                p.custom_spacing,
                p.negative_custom_spacing,
                p.alternative_words,
                p.negative_alternative_words,
                p.search_options,
                p.negative_search_options,
                order,
                p.match_nikud,
                p.match_taamim,
                scope(p.scope),
                scope(p.negative_scope),
                None,
                mode(p.word_match_mode),
                p.word_match_count,
                p.any_order,
                None,
                p.bold_only,
                self.ranges(),
            )
            .unwrap()
    }

    fn count(&self, engine: &SearchEngine, cancel: Option<u32>) -> Result<CountResult> {
        let p = self.clone();
        engine.count_advanced_with_status(
            p.query,
            p.negative_query,
            p.facets,
            p.distance,
            p.negative_distance,
            p.custom_spacing,
            p.negative_custom_spacing,
            p.alternative_words,
            p.negative_alternative_words,
            p.search_options,
            p.negative_search_options,
            p.match_nikud,
            p.match_taamim,
            scope(p.scope),
            scope(p.negative_scope),
            mode(p.word_match_mode),
            p.word_match_count,
            p.any_order,
            cancel,
            p.bold_only,
            self.ranges(),
        )
    }

    fn by_book(&self, engine: &SearchEngine, cancel: Option<u32>) -> Result<BookCountResult> {
        let p = self.clone();
        engine.count_by_book_advanced_with_status(
            p.query,
            p.negative_query,
            p.facets,
            p.distance,
            p.negative_distance,
            p.custom_spacing,
            p.negative_custom_spacing,
            p.alternative_words,
            p.negative_alternative_words,
            p.search_options,
            p.negative_search_options,
            p.match_nikud,
            p.match_taamim,
            scope(p.scope),
            scope(p.negative_scope),
            mode(p.word_match_mode),
            p.word_match_count,
            p.any_order,
            cancel,
            p.bold_only,
            self.ranges(),
        )
    }

    fn facet_counts(&self, engine: &SearchEngine) -> FacetCountsResult {
        let p = self.clone();
        engine
            .get_facet_counts_advanced_with_status(
                p.query,
                p.negative_query,
                p.facets,
                "/".into(),
                p.distance,
                p.negative_distance,
                p.custom_spacing,
                p.negative_custom_spacing,
                p.alternative_words,
                p.negative_alternative_words,
                p.search_options,
                p.negative_search_options,
                p.match_nikud,
                p.match_taamim,
                scope(p.scope),
                scope(p.negative_scope),
                mode(p.word_match_mode),
                p.word_match_count,
                p.any_order,
                p.bold_only,
                self.ranges(),
            )
            .unwrap()
    }
}

/// Plans built, phrase censuses and section scans on this thread since the last call.
fn work() -> (usize, usize, usize) {
    let (builds, census) = query_plan::stats::take();
    (builds, census, crate::section_scope::stats::take().0)
}

#[test]
fn the_next_page_and_every_count_reuse_one_plan() {
    let (engine, _dir, _books) = section_library();
    let request = Advanced::section();
    work();
    let first = request.page(&engine, 0, ResultsOrder::Catalogue);
    assert_eq!(work(), (1, 0, 3), "one plan, one scan per word");
    let second = request.page(&engine, 5, ResultsOrder::Catalogue);
    let count = request.count(&engine, None).unwrap();
    let by_book = request.by_book(&engine, None).unwrap();
    let facets = request.facet_counts(&engine);
    assert_eq!(work(), (0, 0, 0), "page 2 and the counts never rebuild");
    assert_eq!(count.count, first.total_count);
    assert_eq!(by_book.counts.values().sum::<u32>(), first.total_count);
    assert!(!facets.counts.is_empty());

    // The same answers as a plan built from scratch.
    engine.release_memory();
    assert_eq!(engine.plan_cache.len(), 0);
    let fresh = request.page(&engine, 5, ResultsOrder::Catalogue);
    assert_eq!(work().0, 1);
    let ids = |page: &SearchPageResult| page.results.iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(ids(&fresh), ids(&second));
    assert_eq!(fresh.total_count, second.total_count);
    assert_eq!(request.count(&engine, None).unwrap().count, count.count);
    assert_eq!(
        request.by_book(&engine, None).unwrap().counts,
        by_book.counts
    );
    assert_eq!(
        request.facet_counts(&engine).counts.len(),
        facets.counts.len()
    );

    // Several words in one section are not scored in tiers: a relevance order
    // reuses the same plan.
    work();
    request.page(&engine, 0, ResultsOrder::Relevance);
    request.page(&engine, 5, ResultsOrder::Relevance);
    assert_eq!(work().0, 0);
}

#[test]
fn a_phrase_census_runs_once_per_plan() {
    let (engine, _dir, _books) = section_library();
    let mut request = Advanced::section();
    request.query = format!("{FILLER} {}", COMMON[0]);
    request.scope = 0;
    request.word_match_mode = None;
    request.word_match_count = None;
    work();
    let first = request.page(&engine, 0, ResultsOrder::Catalogue);
    let (builds, census, _) = work();
    assert_eq!(builds, 1);
    assert!(census >= 1);
    assert!(first.total_count > 5);
    request.page(&engine, 5, ResultsOrder::Catalogue);
    request.count(&engine, None).unwrap();
    request.by_book(&engine, None).unwrap();
    assert_eq!(work(), (0, 0, 0));
}

#[test]
fn every_parameter_and_index_change_builds_a_new_plan() {
    let (mut engine, _dir, _books) = section_library();
    let base = Advanced::section();
    let options = |word: &str, option: &str, on: bool| {
        HashMap::from([(word.to_string(), HashMap::from([(option.to_string(), on)]))])
    };
    type Change = (&'static str, Box<dyn Fn(&mut Advanced)>);
    let changes: Vec<Change> = vec![
        (
            "query",
            Box::new(|r| r.query.push_str(&format!(" {MEDIUM}"))),
        ),
        (
            "negative_query",
            Box::new(|r| r.negative_query = MEDIUM.into()),
        ),
        ("facets", Box::new(|r| r.facets = vec!["/root".into()])),
        ("distance", Box::new(|r| r.distance = 3)),
        ("negative_distance", Box::new(|r| r.negative_distance = 3)),
        (
            "custom_spacing",
            Box::new(|r| {
                r.custom_spacing.insert("0".into(), "2".into());
            }),
        ),
        (
            "negative_custom_spacing",
            Box::new(|r| {
                r.negative_custom_spacing.insert("0".into(), "2".into());
            }),
        ),
        (
            "alternative_words",
            Box::new(|r| {
                r.alternative_words.insert(0, vec![MEDIUM.into()]);
            }),
        ),
        (
            "negative_alternative_words",
            Box::new(|r| {
                r.negative_alternative_words.insert(0, vec![MEDIUM.into()]);
            }),
        ),
        (
            "search_options",
            Box::new(move |r| {
                r.search_options = options(&format!("{RARE}_0"), "קידומות", true);
            }),
        ),
        (
            "search_options false",
            Box::new(move |r| {
                r.search_options = options(&format!("{RARE}_0"), "קידומות", false);
            }),
        ),
        (
            "negative_search_options",
            Box::new(move |r| {
                r.negative_search_options = options(&format!("{MEDIUM}_0"), "קידומות", true);
            }),
        ),
        ("match_nikud", Box::new(|r| r.match_nikud = true)),
        ("match_taamim", Box::new(|r| r.match_taamim = true)),
        ("scope", Box::new(|r| r.scope = 1)),
        ("negative_scope", Box::new(|r| r.negative_scope = 1)),
        ("word_match_mode", Box::new(|r| r.word_match_mode = Some(1))),
        (
            "word_match_count",
            Box::new(|r| r.word_match_count = Some(3)),
        ),
        ("any_order", Box::new(|r| r.any_order = Some(true))),
        ("bold_only", Box::new(|r| r.bold_only = Some(true))),
        (
            "line_ranges",
            Box::new(|r| {
                r.line_ranges = Some(vec![("/books/1.txt".into(), 0, 30)]);
            }),
        ),
    ];
    base.count(&engine, None).unwrap();
    for (name, change) in &changes {
        let mut changed = base.clone();
        change(&mut changed);
        work();
        base.count(&engine, None).unwrap();
        assert_eq!(work().0, 0, "{name}: the base plan stays cached");
        changed.count(&engine, None).unwrap();
        assert_eq!(work().0, 1, "{name} must build its own plan");
        changed.count(&engine, None).unwrap();
        assert_eq!(work().0, 0, "{name}: its plan is then reused");
    }

    let rebuilds = |engine: &SearchEngine, what: &str| {
        work();
        let count = base.count(engine, None).unwrap().count;
        assert_eq!(work().0, 1, "{what} must invalidate the plan");
        count
    };
    let before = base.count(&engine, None).unwrap().count;
    // A dictionary change.
    engine.set_acronyms_dictionary_path("/nonexistent/acronyms.json".into());
    assert_eq!(rebuilds(&engine, "a dictionary"), before);
    // A book order change.
    engine
        .set_book_order(vec![BookOrderEntry {
            file_path: "/books/0.txt".into(),
            catalogue_order: 40,
            generation_order: 0,
        }])
        .unwrap();
    rebuilds(&engine, "the book order");
    engine.release_memory();
    rebuilds(&engine, "release_memory");
    // The index itself: a new book holding all three words in one section.
    engine
        .add_text_book_placed(
            "ספר חדש".into(),
            "/root".into(),
            "/books/new.txt".into(),
            30,
            0,
            format!(
                "<h1>ספר</h1>\n<h2>פרק</h2>\n{RARE}\n{} {}",
                COMMON[0], COMMON[1]
            ),
            None,
            TextStorage::InIndex,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    let after = rebuilds(&engine, "a commit");
    assert_eq!(after, before + 2);
}

fn cancelled(err: &anyhow::Error) -> bool {
    crate::lexical_cancellation::LexicalSearchCancelled::is(err)
}

#[test]
fn a_cancelled_build_stores_nothing_and_reports_the_cancellation() {
    let (engine, _dir, _books) = section_library();
    let request = Advanced::section();
    for by_book in [false, true] {
        let handle = engine.lexical_cancellation_handle();
        super::lexical_checkpoint_tests::on_section_prepass(move || handle.cancel(5));
        let err = if by_book {
            request.by_book(&engine, Some(5)).err()
        } else {
            request.count(&engine, Some(5)).map(|_| ()).err()
        };
        assert!(cancelled(&err.unwrap()));
        assert_eq!(engine.plan_cache.len(), 0);
    }
    work();
    assert!(request.count(&engine, Some(6)).unwrap().count > 0);
    assert_eq!(work().0, 1);
    assert_eq!(engine.plan_cache.len(), 1);
}

#[test]
fn a_waiter_builds_its_own_plan_when_the_owner_is_cancelled() {
    let (engine, _dir, _books) = section_library();
    let request = Advanced::section();
    let expected = {
        let count = request.count(&engine, None).unwrap().count;
        engine.release_memory();
        count
    };
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        let owner = s.spawn(|| {
            super::lexical_checkpoint_tests::on_section_prepass(move || {
                entered_tx.send(()).unwrap();
                go_rx.recv().unwrap();
            });
            request.count(&engine, Some(1))
        });
        entered_rx.recv().unwrap();
        let waiter = s.spawn(|| request.count(&engine, Some(2)));
        // The waiter queues on the owner's build.
        std::thread::sleep(std::time::Duration::from_millis(50));
        engine.cancel_lexical_search(1);
        go_tx.send(()).unwrap();
        assert!(cancelled(&owner.join().unwrap().err().unwrap()));
        assert_eq!(waiter.join().unwrap().unwrap().count, expected);
    });
    assert_eq!(engine.plan_cache.len(), 1);
}

#[test]
fn a_count_cancelled_at_any_moment_reports_the_cancellation() {
    let (engine, _dir, _books) = section_library();
    let mut request = Advanced::section();
    // A SameSection negative adds a second wrapped section scan.
    request.negative_query = format!("{MEDIUM} {FILLER}");
    let mut outcomes = [0usize; 2];
    for round in 0..60u32 {
        engine.release_memory();
        let id = 100 + round;
        let handle = engine.lexical_cancellation_handle();
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(std::time::Duration::from_micros(u64::from(round) * 150));
                handle.cancel(id);
            });
            let result = if round % 2 == 0 {
                request.count(&engine, Some(id)).map(|_| ())
            } else {
                request.by_book(&engine, Some(id)).map(|_| ())
            };
            match result {
                Ok(()) => outcomes[0] += 1,
                Err(err) => {
                    assert!(cancelled(&err), "round {round}: {err:#}");
                    outcomes[1] += 1;
                }
            }
        });
    }
    assert!(outcomes[1] > 0, "{outcomes:?}");
}

/// A phrase whose two positions match ten terms each, in one segment, lines of
/// different lengths so BM25 orders them.
fn fanout_engine() -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    for (i, letter) in ["א", "ב", "ג", "ד", "ה", "ו", "ז", "ח", "ט", "י"]
        .iter()
        .enumerate()
    {
        let filler = vec![FILLER; i].join(" ");
        engine
            .add_document_at(
                i as u64 + 1,
                "title",
                "ref",
                "/root",
                &format!("עמוד{letter} שער{letter} {filler}"),
                0,
                false,
                "/books/a.txt",
                None,
                None,
                None,
            )
            .unwrap();
    }
    engine.commit().unwrap();
    engine.merge_into_one_segment();
    (engine, dir)
}

fn fanout_ids(engine: &SearchEngine, max_expansions: u32, order: ResultsOrder) -> Vec<u64> {
    engine
        .search(
            vec!["עמוד.*".into(), "שער.*".into()],
            vec!["/root".into()],
            100,
            0,
            0,
            max_expansions,
            order,
            None,
            None,
            None,
        )
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect()
}

#[test]
fn a_phrase_exactly_at_the_expansion_ceiling_keeps_the_exact_path() {
    let (engine, _dir) = fanout_engine();
    assert_eq!(engine.index_reader.searcher().segment_readers().len(), 1);
    let text_field = engine.schema.get_field("text").unwrap();
    let phrase = RegexPhraseQuery::new(text_field, vec!["עמוד.*".into(), "שער.*".into()]);
    let regexes = phrase.regexes().unwrap();
    // 10 + 10 terms: 20 is within the ceiling, 19 is one over it.
    assert!(!engine
        .phrase_exceeds_max_expansions(regexes, text_field, 20)
        .unwrap());
    assert!(engine
        .phrase_exceeds_max_expansions(regexes, text_field, 19)
        .unwrap());
    let all: Vec<u64> = (1..=10).collect();
    let sorted = |mut ids: Vec<u64>| {
        ids.sort_unstable();
        ids
    };
    // At the ceiling: the exact BM25 path, ranked as under a roomy ceiling.
    let exact = fanout_ids(&engine, 1_000, ResultsOrder::Relevance);
    assert_eq!(sorted(exact.clone()), all);
    assert_eq!(fanout_ids(&engine, 20, ResultsOrder::Relevance), exact);
    // One over it: the degrade path, with the same hits.
    assert_eq!(
        sorted(fanout_ids(&engine, 19, ResultsOrder::Relevance)),
        all
    );
    assert_eq!(fanout_ids(&engine, 19, ResultsOrder::Catalogue), all);
}

#[test]
fn callers_waiting_on_a_plan_that_is_not_kept_share_it() {
    let (engine, _dir, _books) = section_library();
    let engine = Arc::new(engine);
    let request = Advanced::section();
    let expected = request.count(&engine, None).unwrap().count;
    engine.release_memory();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let builds: Vec<usize> = std::thread::scope(|s| {
        let owner = {
            let engine = Arc::clone(&engine);
            let request = request.clone();
            s.spawn(move || {
                let during = Arc::clone(&engine);
                // Mid-build the epoch moves: the owner's plan cannot be kept.
                super::lexical_checkpoint_tests::on_section_prepass(move || {
                    entered_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    during.release_memory();
                });
                work();
                let count = request.count(&engine, None).unwrap().count;
                (count, work().0)
            })
        };
        entered_rx.recv().unwrap();
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                s.spawn(|| {
                    work();
                    let count = request.count(&engine, None).unwrap().count;
                    (count, work().0)
                })
            })
            .collect();
        // Both queue on the owner's build.
        std::thread::sleep(std::time::Duration::from_millis(100));
        go_tx.send(()).unwrap();
        std::iter::once(owner)
            .chain(waiters)
            .map(|thread| {
                let (count, builds) = thread.join().unwrap();
                assert_eq!(count, expected);
                builds
            })
            .collect()
    });
    assert_eq!(builds, [1, 0, 0], "one build, shared");
    assert_eq!(engine.plan_cache.len(), 0);
}

impl Advanced {
    /// `rank_matters` for this request, and the query built with and without ranking.
    fn ranked_both_ways(&self, engine: &SearchEngine) -> (bool, String, String) {
        let ranges =
            crate::line_ranges::LineRanges::new(&self.ranges().unwrap_or_default()).unwrap();
        let voc = SearchText::new(self.match_nikud, self.match_taamim).in_bold(self.bold_only);
        let match_mode = WordMatch::from_api(mode(self.word_match_mode), self.word_match_count);
        let (scope, negative_scope) = (scope(self.scope), scope(self.negative_scope));
        let request = query_plan::AdvancedRequest {
            query: &self.query,
            negative_query: &self.negative_query,
            facets: &self.facets,
            distance: self.distance,
            negative_distance: self.negative_distance,
            custom_spacing: &self.custom_spacing,
            negative_custom_spacing: &self.negative_custom_spacing,
            alternative_words: &self.alternative_words,
            negative_alternative_words: &self.negative_alternative_words,
            search_options: &self.search_options,
            negative_search_options: &self.negative_search_options,
            voc,
            scope: &scope,
            negative_scope: &negative_scope,
            match_mode: &match_mode,
            any_order: self.any_order.unwrap_or(false),
            rank: true,
            ranges: &ranges,
        };
        let build = |rank| {
            let (query, ..) = engine
                .build_advanced_query_ranked(
                    &self.query,
                    self.distance,
                    &self.custom_spacing,
                    self.any_order.unwrap_or(false),
                    &self.alternative_words,
                    &self.search_options,
                    self.facets.clone(),
                    &voc,
                    &scope,
                    &match_mode,
                    true,
                    rank,
                    &ranges,
                )
                .unwrap();
            format!("{query:?}")
        };
        (
            query_plan::rank_matters(&request),
            build(true),
            build(false),
        )
    }
}

#[test]
fn ranking_is_keyed_only_where_it_changes_the_query() {
    let (engine, _dir, _books) = section_library();
    let prefixes = |word: &str| {
        HashMap::from([(
            format!("{word}_0"),
            HashMap::from([("קידומות".to_string(), true)]),
        )])
    };
    let nikud_option = HashMap::from([(
        format!("{}_1", COMMON[0]),
        HashMap::from([(hebrew_query::OPT_MATCH_NIKUD.to_string(), true)]),
    )]);
    let two = format!("{} {}", COMMON[0], COMMON[1]);
    let three = format!("{RARE} {} {}", COMMON[0], COMMON[1]);
    let mut unranked: Vec<Advanced> = Vec::new();
    for (query, scope, mode, count) in [
        (three.clone(), 2, Some(0), None),
        (three.clone(), 2, Some(2), Some(2)),
        (three.clone(), 2, Some(1), None),
        (two.clone(), 1, None, None),
        (two.clone(), 0, Some(1), None),
        (three.clone(), 0, Some(2), Some(2)),
        (two.clone(), 0, Some(3), None),
    ] {
        let mut r = Advanced::section();
        (r.query, r.scope, r.word_match_mode, r.word_match_count) = (query, scope, mode, count);
        r.search_options = prefixes(RARE);
        unranked.push(r);
    }
    for (query, nikud) in [(two.clone(), true), (RARE.to_string(), true)] {
        let mut r = Advanced::section();
        (r.query, r.scope, r.word_match_mode, r.match_nikud) = (query, 0, None, nikud);
        unranked.push(r);
    }
    let mut by_option = Advanced::section();
    (by_option.query, by_option.scope, by_option.word_match_mode) = (two.clone(), 0, None);
    by_option.search_options = nikud_option;
    unranked.push(by_option);
    for request in &unranked {
        let (matters, ranked, plain) = request.ranked_both_ways(&engine);
        assert!(!matters, "{}", request.query);
        assert_eq!(ranked, plain, "{} scope {}", request.query, request.scope);
    }

    // A single word in any scope, and an ordered phrase, are ranked.
    let mut single = Advanced::section();
    single.query = COMMON[0].into();
    single.search_options = prefixes(COMMON[0]);
    let (matters, ranked, plain) = single.ranked_both_ways(&engine);
    assert!(matters);
    assert_ne!(ranked, plain);
    let mut phrase = Advanced::section();
    (phrase.query, phrase.scope, phrase.word_match_mode) = (two, 0, None);
    assert!(phrase.ranked_both_ways(&engine).0);

    // So a relevance page and its counts share one plan.
    let request = Advanced::section();
    work();
    request.page(&engine, 0, ResultsOrder::Relevance);
    request.count(&engine, None).unwrap();
    request.by_book(&engine, None).unwrap();
    assert_eq!(work().0, 1);
}

#[test]
fn a_degraded_phrase_meters_every_position_and_its_cross_line_words() {
    let (engine, _dir, _books) = section_library();
    let text_field = engine.schema.get_field("text").unwrap();
    let word = hebrew_query::WordPattern::Literal(COMMON[0].into());
    let ((query, _), metered) = query_plan::PlanMeter::metering(|| {
        let scope = TermExpansionScope::new(engine.index_reader.searcher(), &[], None);
        // One allowed expansion: the repeated word overflows it and degrades.
        engine
            .phrase_query_with_degrade(
                &[word.clone(), word.clone()],
                &Proximity::Ordered(vec![0]),
                text_field,
                1,
                true,
                None,
                &scope,
                &Arc::default(),
            )
            .unwrap()
    });
    assert!(format!("{query:?}").contains("TermListPhraseQuery"));
    let len = COMMON[0].len();
    let held = 2 * (std::mem::size_of::<Term>() + len) + 2 * (std::mem::size_of::<String>() + len);
    assert!(metered >= held, "metered {metered} < held {held}");
}

#[test]
fn what_invalidates_plans_also_frees_them() {
    let (mut engine, _dir, _books) = section_library();
    let request = Advanced::section();
    let filled = |engine: &SearchEngine| {
        request.count(engine, None).unwrap();
        assert_eq!(engine.plan_cache.len(), 1);
    };
    filled(&engine);
    engine.set_translation_dictionary_path("/nonexistent/translation.json".into());
    assert_eq!(engine.plan_cache.len(), 0, "a dictionary");
    filled(&engine);
    engine
        .set_book_order(vec![BookOrderEntry {
            file_path: "/books/1.txt".into(),
            catalogue_order: 50,
            generation_order: 0,
        }])
        .unwrap();
    assert_eq!(engine.plan_cache.len(), 0, "the book order");
    filled(&engine);
    engine
        .add_text_book_placed(
            "ספר נוסף".into(),
            "/root".into(),
            "/books/more.txt".into(),
            31,
            0,
            format!("<h1>ספר</h1>\n{FILLER}"),
            None,
            TextStorage::InIndex,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    assert_eq!(engine.plan_cache.len(), 0, "a commit");
}

#[test]
fn retaining_a_snapshot_keeps_its_plans_and_frees_the_others() {
    let (engine, _dir, _books) = section_library();
    Advanced::section().count(&engine, None).unwrap();
    let snapshot = crate::page_cache::snapshot_of(&engine.index_reader.searcher());
    engine.plan_cache.retain_snapshot(snapshot);
    assert_eq!(engine.plan_cache.len(), 1);
    engine.plan_cache.retain_snapshot(snapshot.wrapping_add(1));
    assert_eq!(engine.plan_cache.len(), 0);
}
