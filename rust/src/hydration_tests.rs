//! Hydration of lines up to 100 MiB: the same results in any batching, a match at the very
//! end still found, and token scans that stop on cancel.

use super::*;
use crate::lexical_cancellation::LexicalFlag;
use tempfile::TempDir;

const MIB: usize = 1 << 20;
const RED: &str = "<font color=red>";

fn filler(bytes: usize) -> String {
    let word = "מילה ";
    word.repeat(bytes / word.len())
}

/// A huge line with every snippet feature at its end, then the line its phrase continues on.
fn huge_book(bytes: usize) -> String {
    [
        "פתיחה מחט".to_string(),
        format!(
            "{}מחט <b>מודגש</b> וְהָאָרֶץ גוף<sup class=\"footnote-marker\">1</sup><i class=\"footnote\">הערה נעלמה</i> שמע",
            filler(bytes)
        ),
        "ישראל עוד".to_string(),
    ]
    .join("\n")
}

fn huge_engine(bytes: usize) -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine
        .add_text_book_placed(
            "ספר ארוך".into(),
            "/huge".into(),
            "/huge.txt".into(),
            0,
            0,
            huge_book(bytes),
            None,
            TextStorage::InIndex,
            None,
        )
        .unwrap();
    engine
        .add_pdf_book_placed(
            "סרוק".into(),
            "/huge".into(),
            "/huge.pdf".into(),
            1,
            0,
            vec![
                PdfPageInput {
                    reference: "עמוד 1".into(),
                    text: format!("{}\nמחט בעמוד", filler(bytes)),
                    page_index: 0,
                },
                PdfPageInput {
                    reference: "עמוד 2".into(),
                    text: "מחט קצר".into(),
                    page_index: 1,
                },
            ],
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    (engine, dir)
}

fn exact(engine: &SearchEngine, query: &str, nikud: bool, bold: Option<bool>) -> Vec<SearchResult> {
    engine
        .search_exact(
            query.into(),
            vec![],
            100,
            0,
            ResultsOrder::Catalogue,
            nikud,
            false,
            None,
            None,
            bold,
            None,
        )
        .unwrap()
}

fn snap(r: &SearchResult) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{:?}|{}",
        r.title,
        r.reference,
        r.text,
        r.id,
        r.segment,
        r.is_pdf,
        r.file_path,
        r.text_status,
        r.continues_to_next_line
    )
}

/// The results of `search`, checked to be the same when every hit is its own batch.
fn in_any_batching(search: impl Fn() -> Vec<SearchResult>) -> Vec<SearchResult> {
    let whole = search();
    let split = crate::hydration::with_batch_bytes(0, &search);
    assert_eq!(
        whole.iter().map(snap).collect::<Vec<_>>(),
        split.iter().map(snap).collect::<Vec<_>>()
    );
    whole
}

/// The hit on the huge line (or page): painted at the match and no longer than a snippet.
fn huge_hit<'a>(results: &'a [SearchResult], path: &str, segment: u64, word: &str) -> &'a str {
    let hit = results
        .iter()
        .find(|r| r.file_path == path && r.segment == segment)
        .unwrap_or_else(|| panic!("no hit on {path}:{segment} for {word}"));
    assert_eq!(hit.text_status, TextStatus::Ok);
    assert!(
        hit.text.contains(&format!("{RED}{word}")),
        "{word} unpainted: {}",
        hit.text
    );
    assert!(
        hit.text.len() < 8 * 1024,
        "{word}: {} bytes",
        hit.text.len()
    );
    &hit.text
}

fn assert_huge_line_snippets(bytes: usize) {
    let (engine, _dir) = huge_engine(bytes);
    let found = in_any_batching(|| exact(&engine, "מחט", false, None));
    assert_eq!(found.len(), 4);
    huge_hit(&found, "/huge.txt", 1, "מחט");
    huge_hit(&found, "/huge.pdf", 0, "מחט");

    let bold = in_any_batching(|| exact(&engine, "מודגש", false, Some(true)));
    huge_hit(&bold, "/huge.txt", 1, "מודגש");

    let vocalized = in_any_batching(|| exact(&engine, "וְהָאָרֶץ", true, None));
    huge_hit(&vocalized, "/huge.txt", 1, "וְהָאָרֶץ");
    crate::vocalized_snippet::set_enabled(true);
    let shown_vocalized = in_any_batching(|| exact(&engine, "והארץ", false, None));
    crate::vocalized_snippet::set_enabled(false);
    huge_hit(&shown_vocalized, "/huge.txt", 1, "וְהָאָרֶץ");

    let note = in_any_batching(|| exact(&engine, "נעלמה", false, None));
    let html = huge_hit(&note, "/huge.txt", 1, "נעלמה");
    assert!(html.contains("<otzaria-note>"), "{html}");

    let crossing = in_any_batching(|| exact(&engine, "שמע ישראל", false, None));
    assert_eq!(crossing.len(), 1);
    assert!(crossing[0].continues_to_next_line);
    assert!(crossing[0].text.contains("<br>"));
    assert!(crossing[0].text.len() < 8 * 1024);
}

#[test]
fn a_one_mib_line_shows_its_last_words_in_any_batching() {
    assert_huge_line_snippets(MIB);
}

#[test]
#[ignore = "indexing a 10 MiB line takes minutes in a debug build; run explicitly"]
fn a_ten_mib_line_shows_its_last_words_in_any_batching() {
    assert_huge_line_snippets(10 * MIB);
}

#[test]
#[ignore = "indexes 200 MiB; run explicitly"]
fn a_hundred_mib_line_shows_its_last_words_in_any_batching() {
    assert_huge_line_snippets(100 * MIB);
}

#[test]
fn batches_split_by_estimated_bytes_without_loading_text() {
    let (engine, _dir) = huge_engine(MIB);
    let searcher = engine.index_reader.searcher();
    let text = engine.schema.get_field("text").unwrap();
    let addresses: Vec<DocAddress> = searcher
        .search(&AllQuery, &TopDocs::with_limit(10).order_by_score())
        .unwrap()
        .into_iter()
        .map(|(_, address)| address)
        .collect();
    let estimates = crate::hydration::estimated_bytes(&searcher, text, &addresses, 1, false);
    // The opening line ends open onto the huge one, which cross-line snippets would load.
    let with_next = crate::hydration::estimated_bytes(&searcher, text, &addresses, 1, true);
    let extra = with_next.iter().sum::<usize>() - estimates.iter().sum::<usize>();
    assert!(extra > MIB / 2, "{extra}");
    let mut sorted = estimates.clone();
    sorted.sort_unstable();
    // Three short lines and pages, two of about a MiB.
    assert!(sorted[..3].iter().all(|&bytes| bytes < 1024), "{sorted:?}");
    for &bytes in &sorted[3..] {
        assert!((MIB * 3 / 4..MIB * 2).contains(&bytes), "{sorted:?}");
    }
    assert_eq!(crate::hydration::batches(&estimates, 16 * MIB).len(), 1);
    assert!(crate::hydration::batches(&estimates, MIB).len() >= 2);
}

#[test]
fn a_page_within_the_budget_is_one_batch_by_an_upper_bound() {
    let (engine, _dir) = huge_engine(MIB);
    let searcher = engine.index_reader.searcher();
    let text = engine.schema.get_field("text").unwrap();
    let addresses: Vec<DocAddress> = searcher
        .search(&AllQuery, &TopDocs::with_limit(10).order_by_score())
        .unwrap()
        .into_iter()
        .map(|(_, address)| address)
        .collect();
    for (copies, next_lines) in [(1, false), (2, false), (1, true), (2, true)] {
        let estimates =
            crate::hydration::estimated_bytes(&searcher, text, &addresses, copies, next_lines);
        let fits = |budget| {
            crate::hydration::fits_one_batch(
                &searcher, text, &addresses, copies, next_lines, budget,
            )
        };
        // A dense grid: a bound that drops any hit's next line fits a budget below the sum.
        let sum = estimates.iter().sum::<usize>();
        for budget in (0..=8 * MIB).step_by(16 << 10).chain([usize::MAX]) {
            if fits(budget) {
                assert!(sum <= budget, "{copies} {next_lines}: {sum} > {budget}");
                assert_eq!(crate::hydration::batches(&estimates, budget).len(), 1);
            }
        }
        assert!(fits(16 * MIB));
        assert!(!fits(MIB));
    }
}

#[test]
fn scan_analyzers_stop_on_cancel_with_the_plain_analyzers_allocations() {
    let dir = TempDir::new().unwrap();
    let engine = SearchEngine::new(dir.path().to_str().unwrap());
    let searcher = engine.index_reader.searcher();
    let line = format!("{}רמב\"ם", filler(64 * 1024));
    let tokens = |mut analyzer: TextAnalyzer| {
        let mut stream = analyzer.token_stream(&line);
        let mut out = Vec::new();
        while let Some(token) = stream.next() {
            out.push((
                token.offset_from,
                token.offset_to,
                token.position,
                token.position_length,
                token.text.clone(),
            ));
        }
        out
    };
    let calls = |analyzer: &TextAnalyzer| {
        let (_, usage) = crate::allocation_counter::measure(|| {
            let mut analyzer = analyzer.clone();
            let mut stream = analyzer.token_stream("שלום עולם");
            while stream.advance() {}
        });
        usage.calls
    };
    for name in [DISPLAY_ANALYZER, VOCALIZED_DISPLAY_ANALYZER, "hebrew"] {
        let plain = searcher.index().tokenizers().get(name).unwrap();
        let raised = Arc::new(AtomicBool::new(false));
        let _scope = crate::hydration::scan_scope(&LexicalFlag::shared(&raised));
        let scan = crate::hydration::analyzer(&searcher, name).unwrap();
        assert_eq!(tokens(scan.clone()), tokens(plain.clone()), "{name}");
        // A copy registered with the filter, not a wrapper boxing every stream once more.
        assert_eq!(calls(&scan), calls(&plain), "{name}");
        raised.store(true, Ordering::Relaxed);
        assert!(tokens(scan).is_empty(), "{name}");
    }
}

#[test]
fn only_long_stored_lines_move_out_of_their_documents() {
    let dir = TempDir::new().unwrap();
    let engine = SearchEngine::new(dir.path().to_str().unwrap());
    let stored = engine.schema.get_field(TEXT_STORED_FIELD).unwrap();
    let fields = StoredTextFields::of(&engine.schema).unwrap();
    let document = |text: &str| {
        let mut document = TantivyDocument::new();
        document.add_text(stored, text);
        document
    };
    // A short line is read from its document as before: splitting costs more than it saves.
    let short = "שורה קצרה";
    let (kept, taken) = fields.take(document(short));
    assert!(taken.is_none());
    assert_eq!(kept.get_first(stored).and_then(|v| v.as_str()), Some(short));
    // The boundary: one byte short is copied, the threshold itself moves.
    let sized = |bytes: usize| {
        let mut text = filler(bytes);
        text.push_str(&"a".repeat(bytes - text.len()));
        text
    };
    let below = sized(crate::hydration::MOVE_TEXT_FROM - 1);
    let (kept, taken) = fields.take(document(&below));
    assert!(taken.is_none());
    assert_eq!(
        kept.get_first(stored).and_then(|v| v.as_str()),
        Some(&*below)
    );
    let long = sized(crate::hydration::MOVE_TEXT_FROM);
    let (slim, taken) = fields.take(document(&long));
    assert_eq!(taken.unwrap().plain, long);
    assert!(slim.get_first(stored).is_none());
}

#[test]
fn a_long_open_line_with_an_in_line_match_does_not_continue() {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    // Long enough to read `lineLast` before its in-line scan; both lines end open.
    let long = filler(SearchEngine::CROSS_LINE_COLUMN_FIRST_BYTES + 16);
    for (order, (path, line)) in [
        ("/in_line.txt", format!("{long}שמע ישראל באמצע שמע")),
        ("/seam.txt", format!("{long}שמע")),
    ]
    .into_iter()
    .enumerate()
    {
        engine
            .add_text_book_placed(
                "ספר".into(),
                "/long".into(),
                path.into(),
                order as u32,
                0,
                format!("{line}\nישראל עוד"),
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
    }
    engine.commit().unwrap();
    let found = in_any_batching(|| exact(&engine, "שמע ישראל", false, None));
    let continues = |path: &str| {
        let hit = found
            .iter()
            .find(|r| r.file_path == path && r.segment == 0)
            .unwrap_or_else(|| panic!("no hit on {path}"));
        assert!(hit.text.contains(RED), "{path}: {}", hit.text);
        hit.continues_to_next_line
    };
    assert!(continues("/seam.txt"));
    assert!(!continues("/in_line.txt"));
}

fn needle_phrase() -> PhraseHighlight {
    PhraseHighlight {
        per_word_terms: vec![HashSet::from(["מחט".into()]), HashSet::from(["סוף".into()])],
        proximity: Proximity::Ordered(vec![0]),
        analyzer: DISPLAY_ANALYZER,
        cross_line: false,
        alternatives: Vec::new(),
        allow_term_fallback: true,
    }
}

#[test]
fn huge_line_scans_stop_once_the_search_is_cancelled() {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine
        .add_text_book_placed(
            "ספר".into(),
            "/t".into(),
            "/t.txt".into(),
            0,
            0,
            "מחט סוף".into(),
            None,
            TextStorage::InIndex,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    let searcher = engine.index_reader.searcher();
    let field = engine.schema.get_field("text").unwrap();
    let phrase = needle_phrase();
    let query = engine
        .terms_query_from_word_sets(&phrase.per_word_terms, field)
        .unwrap()
        .unwrap();
    let hl = HighlightConfig::default();
    let generator =
        SearchEngine::make_snippet_generator(&searcher, query.as_ref(), field, &hl).unwrap();
    let line = format!("{}מחט סוף", filler(MIB));
    let scan = || {
        let snippet = generator.snippet(&line);
        let phrase_found = SearchEngine::phrase_occurrences(&searcher, &line, &phrase, &[]);
        let bold = SearchEngine::bold_snippet_html(
            &searcher,
            &generator,
            &line,
            &hl,
            None,
            std::slice::from_ref(&(0..line.len())),
            &[],
        );
        (
            !snippet.highlighted().is_empty(),
            phrase_found.is_some(),
            bold.is_some(),
        )
    };
    // Bold painting needs bold terms; the plain generator has none, so it finds nothing.
    assert_eq!(scan(), (true, true, false));
    let raised = Arc::new(AtomicBool::new(true));
    let (cut_short, cancelled_bytes) = crate::allocation_counter::allocated(|| {
        let _scope = crate::hydration::scan_scope(&LexicalFlag::shared(&raised));
        scan()
    });
    assert_eq!(cut_short, (false, false, false));
    let (_, full_bytes) = crate::allocation_counter::allocated(scan);
    assert!(
        cancelled_bytes * 4 < full_bytes,
        "{cancelled_bytes} vs {full_bytes}"
    );
    // A scope that was never raised changes nothing.
    let lowered = Arc::new(AtomicBool::new(false));
    let _scope = crate::hydration::scan_scope(&LexicalFlag::shared(&lowered));
    assert_eq!(scan(), (true, true, false));
}

/// Wall time, heap peak and cancel latency of one page holding a huge line, for the PR.
#[test]
#[ignore = "measurement; run alone with --nocapture"]
fn measure_huge_line_hydration() {
    for bytes in [MIB, 10 * MIB, 100 * MIB] {
        let (engine, _dir) = huge_engine(bytes);
        let start = Instant::now();
        let (found, peak) = crate::allocation_counter::peak_live_bytes_all_threads(|| {
            exact(&engine, "מחט", false, None).len()
        });
        let elapsed = start.elapsed();
        let (_, phrase_peak) = crate::allocation_counter::peak_live_bytes_all_threads(|| {
            exact(&engine, "שמע ישראל", false, None).len()
        });
        let cancellations = LexicalCancellations::default();
        let (outcome, cancelled_at) = std::thread::scope(|scope| {
            let timer = scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                cancellations.cancel(1);
                Instant::now()
            });
            let outcome = cancellations.begin(Some(1)).scope(|| {
                let searcher = engine.index_reader.searcher();
                let field = engine.schema.get_field("text").unwrap();
                let query = engine
                    .terms_query_from_word_sets(&[HashSet::from(["מחט".into()])], field)?
                    .unwrap();
                let addresses: Vec<DocAddress> = searcher
                    .search(&AllQuery, &TopDocs::with_limit(10).order_by_score())?
                    .into_iter()
                    .map(|(_, address)| address)
                    .collect();
                SearchEngine::build_results(
                    &engine.schema,
                    &searcher,
                    query.as_ref(),
                    field,
                    addresses,
                    &HighlightConfig::default(),
                    None,
                )
            });
            (outcome, timer.join().unwrap())
        });
        println!(
            "line {} MiB: {found} hits in {elapsed:?}, heap peak {} MiB, cross-line peak {} MiB, \
             cancelled: {}, stop {:?} after the cancel",
            bytes / MIB,
            peak / MIB,
            phrase_peak / MIB,
            outcome.is_err(),
            cancelled_at.elapsed()
        );
    }
}
