//! Cancellation reaching lexical preparation: the SameSection pre-pass, cross-line
//! evaluation and highlight patterns (issue #106, task 04).
use super::*;
use std::cell::RefCell;
use std::sync::atomic::AtomicUsize;
use tempfile::TempDir;

type Hook = Box<dyn FnOnce()>;

thread_local! {
    static BEFORE_SECTION_PREPASS: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Runs once, on the thread that installed it, after the words materialized and
/// before the section pre-pass scans them.
pub(super) fn before_section_prepass() {
    let hook = BEFORE_SECTION_PREPASS.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

/// Installs the one-shot hook [`before_section_prepass`] runs on this thread.
pub(super) fn on_section_prepass(hook: impl FnOnce() + 'static) {
    BEFORE_SECTION_PREPASS.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

fn cancelled(err: &anyhow::Error) -> bool {
    LexicalSearchCancelled::is(err)
}

fn book_engine(text: &str) -> (SearchEngine, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine
        .add_text_book_placed(
            "ספר הבדיקה".into(),
            "/root".into(),
            "/books/a.txt".into(),
            7,
            0,
            text.into(),
            None,
            TextStorage::InIndex,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    (engine, dir)
}

fn section_engine() -> (SearchEngine, TempDir) {
    book_engine(
        "<h1>ספר הבדיקה</h1>\n<h2>סימן א</h2>\nדין אינו מתכוין בשבת\nודין מתעסק בחלבים\n\
         <h2>סימן ב</h2>\nכאן נדון רק במלאכת שבת\nמתעסק וגם אינו מתכוין באותה שורה",
    )
}

fn section_words_query(engine: &SearchEngine) -> Result<(Box<dyn Query>, bool)> {
    let words = ["מתכוין", "מתעסק"].map(hebrew_query::WordPattern::parse);
    engine.scoped_words_query(
        &words,
        &[],
        engine.schema.get_field("text").unwrap(),
        1_000,
        &SearchScope::SameSection,
        None,
        &WordMatch::All,
        &TermExpansionScope::new(engine.index_reader.searcher(), &[], None),
    )
}

#[test]
fn a_cancel_after_materialization_stops_the_section_prepass() {
    let (engine, _dir) = section_engine();
    let handle = engine.lexical_cancellation_handle();
    // B is running when A is cancelled.
    let other = engine.lexical_cancellations.begin(Some(2));
    let request = engine.lexical_cancellations.begin(Some(1));
    let result = request.scope(|| {
        BEFORE_SECTION_PREPASS.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || handle.cancel(1)));
        });
        let prepass = section_words_query(&engine);
        assert!(
            prepass.as_ref().is_err_and(cancelled),
            "the pre-pass must stop instead of building the section filter"
        );
        prepass.map(|_| ())
    });
    assert!(cancelled(&result.err().unwrap()));
    // Its words were cached before the cancel; B's own query serves them.
    let query = other.scope(|| section_words_query(&engine)).unwrap().0;
    let searcher = engine.index_reader.searcher();
    assert_eq!(searcher.search(&*query, &Count).unwrap(), 3);
}

#[test]
fn a_cancel_mid_scan_stops_cross_line_evaluation_within_one_check_interval() {
    const LINES: usize = 12_000;
    // Every line starts with the second word and ends with the first: each seam matches.
    let text = vec!["דהו אבג"; LINES].join("\n");
    let (engine, _dir) = book_engine(&text);
    let searcher = engine.index_reader.searcher();
    let segments: Vec<_> = searcher
        .segment_readers()
        .iter()
        .map(|reader| reader.segment_id())
        .collect();
    let visited = Arc::new(AtomicUsize::new(0));
    let handle = Arc::new(engine.lexical_cancellation_handle());
    const CANCEL_AT: usize = 10;
    for &segment in &segments {
        let (visited, handle) = (Arc::clone(&visited), Arc::clone(&handle));
        crate::cross_line::test_hooks::on_visit(
            segment,
            Arc::new(move || {
                if visited.fetch_add(1, Ordering::Relaxed) + 1 == CANCEL_AT {
                    handle.cancel(41);
                }
            }),
        );
    }
    let search = |id| {
        engine.search_and_count_exact(
            "אבג דהו".into(),
            vec![],
            10,
            0,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            Some(id),
            None,
            None,
        )
    };
    let result = search(41);
    for &segment in &segments {
        crate::cross_line::test_hooks::clear(segment);
    }
    assert!(cancelled(&result.err().expect("cancelled mid-scan")));
    // An edge scan is one task per segment; each looks again within 4,096 documents.
    let after_cancel = visited.load(Ordering::Relaxed) - CANCEL_AT;
    assert!(
        after_cancel <= 4_096 * segments.len(),
        "{after_cancel} documents visited after the cancel"
    );
    // Without the checks, both edge scans would visit every line.
    assert!(visited.load(Ordering::Relaxed) < 2 * LINES - 4_096 * segments.len());
    // Another request on the same engine is untouched, and finds every seam.
    let page = search(42).unwrap();
    assert_eq!(page.total_count as usize, LINES - 1);
    assert_eq!(page.results.len(), 10);
    // The cancelled id stays cancelled.
    assert!(cancelled(&search(41).err().unwrap()));
}

#[test]
fn cross_line_weight_takes_the_flag_of_the_thread_building_it() {
    let (engine, _dir) = book_engine("דהו אבג\nדהו אבג\nדהו אבג");
    let searcher = engine.index_reader.searcher();
    let schema = engine.schema.clone();
    let text = schema.get_field("text").unwrap();
    let words = [
        crate::cross_line::CrossLineWord::Terms(vec!["אבג".into()]),
        crate::cross_line::CrossLineWord::Terms(vec!["דהו".into()]),
    ];
    let query = crate::cross_line::CrossLineQuery::new(&schema, text, &words, &[0])
        .unwrap()
        .unwrap();
    let debug = format!("{query:?}");
    let request = engine.lexical_cancellations.begin(Some(7));
    let scoring = tantivy::query::EnableScoring::enabled_from_searcher(&searcher);
    let mut built = None;
    let _ = request.scope(|| {
        engine.cancel_lexical_search(7);
        built = Some(query.weight(scoring).map(|_| ()));
        Ok(())
    });
    assert!(matches!(
        built.unwrap(),
        Err(tantivy::TantivyError::InternalError(message)) if message == LexicalSearchCancelled::MESSAGE
    ));
    // Unwrapped, outside the request: the same query object still evaluates.
    assert_eq!(searcher.search(&query, &Count).unwrap(), 2);
    assert_eq!(
        format!("{query:?}"),
        debug,
        "the flag is no part of the query"
    );
}

#[test]
fn a_cancelled_highlight_pattern_fails_instead_of_painting_the_query_shape() {
    let (engine, _dir) = section_engine();
    let request = engine.lexical_cancellations.begin(Some(9));
    let searcher = engine.index_reader.searcher();
    let text_field = engine.schema.get_field("text").unwrap();
    let mut pattern = None;
    let _ = request.scope(|| {
        engine.cancel_lexical_search(9);
        pattern = Some(engine.compute_index_highlight_pattern(
            &searcher,
            "מתכוין מתעסק",
            0,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            None,
            text_field,
        ));
        Ok(())
    });
    assert!(cancelled(&pattern.unwrap().err().unwrap()));
    // Outside a cancelled request the same pattern paints the matched terms.
    let pattern = engine
        .generate_index_highlight_pattern(
            "מתכוין מתעסק".into(),
            0,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            None,
            Some(10),
            None,
        )
        .unwrap();
    assert!(pattern.is_some());
}

#[test]
fn a_cancelled_request_leaves_another_on_the_pool_running() {
    let (engine, _dir) = book_engine(&vec!["מתכוין"; 64].join("\n"));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    // B runs while A is cancelled.
    let held = engine.lexical_cancellations.begin(Some(22));
    engine.cancel_lexical_search(21);
    let search = |id| {
        pool.install(|| {
            engine.search_exact(
                "מתכוין".into(),
                vec![],
                64,
                0,
                ResultsOrder::Catalogue,
                false,
                false,
                None,
                Some(id),
                None,
                None,
            )
        })
    };
    assert!(cancelled(&search(21).err().unwrap()));
    assert_eq!(search(22).unwrap().len(), 64);
    drop(held);
}
