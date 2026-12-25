//! Ordering the complete bounded semantic session, before the first page is frozen.

#![cfg(all(feature = "semantic-mock", not(feature = "semantic-onnx")))]

use std::collections::BTreeSet;

use search_engine::api::search_engine::{
    BookOrderEntry, ResultsOrder, SearchEngine, SemanticBookInput, SemanticBookLineInput,
    SemanticCancellationToken, SemanticErrorKind, SemanticExecutedMode, SemanticGroupingMode,
    SemanticLexicalMode, SemanticRetrievalMode, SemanticSearchResponse, SemanticVote,
};
use tempfile::TempDir;

#[path = "support/semantic_mock.rs"]
mod semantic_mock;

const BOOKS: u32 = 24;
const QUERY: &str = "הלכה שבת";

fn book_path(book: u32) -> String {
    format!("/books/book-{book:02}.txt")
}

fn orders() -> Vec<BookOrderEntry> {
    (0..BOOKS)
        .map(|book| BookOrderEntry {
            file_path: book_path(book),
            catalogue_order: book,
            // Two books of each era: catalogue order breaks that tie.
            generation_order: (BOOKS - 1 - book) / 2,
        })
        .collect()
}

fn fixture(semantic: bool) -> (SearchEngine, TempDir) {
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("index")).unwrap();
    let mut engine = SearchEngine::new(root.path().join("index").to_str().unwrap());
    let mut books = Vec::new();
    for book in 0..BOOKS {
        let path = book_path(book);
        let mut lines = Vec::new();
        for line in 0..2 {
            // Earlier generations have lower BM25 scores, so sorting just the first
            // relevance page cannot accidentally satisfy the expected first page.
            let text = format!("{QUERY} {}", "פירוש ".repeat((book * 3 + line) as usize));
            engine
                .add_document(
                    line,
                    &format!("ספר {book}"),
                    &format!("סימן {}", line + 1),
                    "/ספרים",
                    &text,
                    u64::from(line),
                    false,
                    &path,
                    Some(0),
                    None,
                )
                .unwrap();
            let id = (u64::from(book + 1) << 32) | u64::from(line + 1);
            lines.push(SemanticBookLineInput {
                line_id: id,
                section_id: u64::from(book + 1) << 32 | 1,
                text,
                line_hash: id,
                reference: format!("סימן {}", line + 1),
                segment: u64::from(line),
            });
        }
        books.push(SemanticBookInput {
            source_book_key: path,
            title: format!("ספר {book}"),
            content_fingerprint: u64::from(book + 1),
            is_pdf: false,
            topics: "/ספרים".to_owned(),
            extra_facets: Vec::new(),
            lines,
        });
    }
    engine.commit().unwrap();
    engine.set_book_order(orders()).unwrap();
    if semantic {
        semantic_mock::configure(&mut engine, &root);
        assert_eq!(
            engine.semantic_index_books(books).unwrap().books_indexed,
            BOOKS
        );
    }
    (engine, root)
}

fn ordered(
    engine: &SearchEngine,
    offset: u32,
    order: ResultsOrder,
    session: &str,
) -> SemanticSearchResponse {
    engine
        .search_semantic_ordered(
            QUERY.to_owned(),
            Vec::new(),
            3,
            offset,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            None,
            Some(session.to_owned()),
            Some(order),
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap()
}

fn ids(response: &SemanticSearchResponse) -> Vec<u64> {
    response.results.iter().map(|item| item.id).collect()
}

fn expected() -> Vec<u64> {
    let mut books = orders();
    books.sort_by_key(|book| (book.generation_order, book.catalogue_order));
    books
        .into_iter()
        .flat_map(|book| {
            let number = book.catalogue_order + 1;
            [1, 2].map(|line| (u64::from(number) << 32) | line)
        })
        .collect()
}

#[test]
fn generation_order_collects_before_showing_the_first_page() {
    let (engine, _root) = fixture(true);
    let relevance = semantic_mock::exact(&engine, QUERY, SemanticRetrievalMode::Hybrid);
    assert_ne!(&ids(&relevance)[..3], &expected()[..3]);

    let page = ordered(&engine, 0, ResultsOrder::Generation, "generation");
    assert!(page.semantic_available);
    assert_eq!(page.executed_mode, SemanticExecutedMode::Hybrid);
    assert_eq!(ids(&page), expected()[..3]);
    assert_eq!(page.lexical_total_count, BOOKS * 2);
    assert!(!page.candidate_window_truncated);
    assert!(!page.counts_are_exact);
    assert!(page.has_more);
}

#[test]
fn generation_pages_preserve_every_result_and_repeat_identically() {
    let (engine, _root) = fixture(true);
    let mut all = Vec::new();
    let first = ordered(&engine, 0, ResultsOrder::Generation, "all");
    let total = first.total_count;
    all.extend(ids(&first));
    let mut offset = 3;
    loop {
        let page = ordered(&engine, offset, ResultsOrder::Generation, "all");
        assert!(!page.session_restarted);
        assert_eq!(page.total_count, total);
        assert_eq!(page.lexical_total_count, BOOKS * 2);
        all.extend(ids(&page));
        if !page.has_more {
            break;
        }
        offset += 3;
        assert!(offset < BOOKS * 2);
    }
    assert_eq!(all, expected());
    assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len());
    assert_eq!(
        ids(&ordered(&engine, 0, ResultsOrder::Generation, "all")),
        ids(&first)
    );
    assert_eq!(
        ids(&ordered(&engine, 3, ResultsOrder::Generation, "all")),
        expected()[3..6]
    );
}

#[test]
fn changing_the_order_cannot_continue_a_relevance_page() {
    let (engine, _root) = fixture(true);
    ordered(&engine, 0, ResultsOrder::Relevance, "shared");
    let changed = ordered(&engine, 3, ResultsOrder::Generation, "shared");
    assert!(changed.session_restarted);
    assert_eq!(ids(&changed), expected()[..3]);
}

#[test]
fn returning_to_a_previous_sidecar_order_also_restarts() {
    let (engine, _root) = fixture(true);
    ordered(&engine, 0, ResultsOrder::Generation, "return-order");
    assert!(ordered(&engine, 3, ResultsOrder::Catalogue, "return-order").session_restarted);
    let back = ordered(&engine, 3, ResultsOrder::Generation, "return-order");
    assert!(back.session_restarted);
    assert_eq!(ids(&back), expected()[..3]);
}

#[test]
fn lexical_fallback_uses_the_same_generation_order_before_paging() {
    let (engine, _root) = fixture(false);
    let first = ordered(&engine, 0, ResultsOrder::Generation, "fallback");
    assert!(!first.semantic_available);
    assert_eq!(first.executed_mode, SemanticExecutedMode::LexicalOnly);
    assert!(first.counts_are_exact);
    assert_eq!(first.total_count, BOOKS * 2);
    assert_eq!(ids(&first), expected()[..3]);
    assert_eq!(
        ids(&ordered(&engine, 3, ResultsOrder::Generation, "fallback")),
        expected()[3..6]
    );
}

#[test]
fn fallback_restarts_for_order_changes_even_when_returning_to_an_old_order() {
    let (engine, _root) = fixture(false);
    let first = ordered(&engine, 0, ResultsOrder::Generation, "fallback-switch");
    assert_eq!(ids(&first), expected()[..3]);
    let second = ordered(&engine, 3, ResultsOrder::Generation, "fallback-switch");
    assert!(!second.session_restarted);
    assert_eq!(ids(&second), expected()[3..6]);
    let changed = ordered(&engine, 3, ResultsOrder::Catalogue, "fallback-switch");
    assert!(changed.session_restarted);
    assert_eq!(
        ids(&changed),
        [(1u64 << 32) | 1, (1u64 << 32) | 2, (2u64 << 32) | 1]
    );
    let back = ordered(&engine, 3, ResultsOrder::Generation, "fallback-switch");
    assert!(back.session_restarted);
    assert_eq!(ids(&back), expected()[..3]);
}

#[test]
fn fallback_restarts_when_the_book_order_or_index_changes() {
    let (mut engine, _root) = fixture(false);
    ordered(&engine, 0, ResultsOrder::Generation, "fallback-update");
    engine
        .set_book_order(
            orders()
                .into_iter()
                .map(|mut book| {
                    book.generation_order = book.catalogue_order;
                    book
                })
                .collect(),
        )
        .unwrap();
    let changed = ordered(&engine, 3, ResultsOrder::Generation, "fallback-update");
    assert!(changed.session_restarted);
    assert_eq!(
        ids(&changed),
        [(1u64 << 32) | 1, (1u64 << 32) | 2, (2u64 << 32) | 1]
    );
    engine
        .add_document(
            2,
            "ספר 0",
            "סימן 3",
            "/ספרים",
            QUERY,
            2,
            false,
            &book_path(0),
            Some(0),
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    assert!(ordered(&engine, 3, ResultsOrder::Generation, "fallback-update").session_restarted);
}

#[test]
fn changing_backend_restarts_both_directions() {
    let (mut engine, root) = fixture(true);
    assert!(ordered(&engine, 0, ResultsOrder::Generation, "backend").semantic_available);
    engine.disable_semantic();
    let fallback = ordered(&engine, 3, ResultsOrder::Generation, "backend");
    assert!(!fallback.semantic_available);
    assert!(fallback.session_restarted);
    assert_eq!(ids(&fallback), expected()[..3]);
    semantic_mock::configure(&mut engine, &root);
    let semantic = ordered(&engine, 3, ResultsOrder::Generation, "backend");
    assert!(semantic.timings.is_some());
    assert!(semantic.session_restarted);
}

#[test]
fn cancelled_order_change_does_not_replace_the_fallback_session() {
    let (engine, _root) = fixture(false);
    ordered(&engine, 0, ResultsOrder::Generation, "cancel-change");
    let token = SemanticCancellationToken::new();
    token.cancel();
    let error = engine
        .search_semantic_ordered(
            QUERY.to_owned(),
            Vec::new(),
            3,
            3,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            None,
            Some("cancel-change".to_owned()),
            Some(ResultsOrder::Catalogue),
            &token,
            None,
        )
        .err()
        .unwrap();
    assert_eq!(error.kind, SemanticErrorKind::Cancelled);
    let next = ordered(&engine, 3, ResultsOrder::Generation, "cancel-change");
    assert!(!next.session_restarted);
    assert_eq!(ids(&next), expected()[3..6]);
}

#[test]
fn concurrent_pages_for_one_fallback_list_remain_consistent() {
    let (engine, _root) = fixture(false);
    ordered(&engine, 0, ResultsOrder::Generation, "concurrent");
    std::thread::scope(|scope| {
        let a = scope.spawn(|| ordered(&engine, 3, ResultsOrder::Generation, "concurrent"));
        let b = scope.spawn(|| ordered(&engine, 6, ResultsOrder::Generation, "concurrent"));
        let a = a.join().unwrap();
        let b = b.join().unwrap();
        assert!(!a.session_restarted);
        assert!(!b.session_restarted);
        assert_eq!(ids(&a), expected()[3..6]);
        assert_eq!(ids(&b), expected()[6..9]);
    });
}

#[test]
fn a_changed_book_order_restarts_the_session() {
    let (engine, _root) = fixture(true);
    let original = ordered(&engine, 0, ResultsOrder::Generation, "catalogue-update");
    assert_eq!(ids(&original), expected()[..3]);
    engine
        .set_book_order(
            orders()
                .into_iter()
                .map(|mut book| {
                    book.generation_order = book.catalogue_order;
                    book
                })
                .collect(),
        )
        .unwrap();
    let updated = ordered(&engine, 3, ResultsOrder::Generation, "catalogue-update");
    assert!(updated.session_restarted);
    assert_eq!(
        ids(&updated),
        [(1u64 << 32) | 1, (1u64 << 32) | 2, (2u64 << 32) | 1]
    );
}

#[test]
fn unmapped_books_follow_known_generations() {
    let (engine, _root) = fixture(true);
    let mut known = orders();
    known.pop();
    engine.set_book_order(known).unwrap();
    let mut actual = Vec::new();
    loop {
        let page = ordered(
            &engine,
            actual.len() as u32,
            ResultsOrder::Generation,
            "unknown",
        );
        actual.extend(ids(&page));
        if !page.has_more {
            break;
        }
    }
    let unknown = u64::from(BOOKS) << 32;
    let mut wanted: Vec<_> = expected()
        .into_iter()
        .filter(|id| id >> 32 != u64::from(BOOKS))
        .collect();
    wanted.extend([unknown | 1, unknown | 2]);
    assert_eq!(actual, wanted);
}

#[test]
fn changed_votes_restart_an_ordered_set_without_changing_another_list() {
    let (engine, _root) = fixture(true);
    let first = ordered(&engine, 0, ResultsOrder::Generation, "voted");
    let independent = ordered(&engine, 0, ResultsOrder::Generation, "independent");
    let voted = engine
        .search_semantic_ordered(
            QUERY.to_owned(),
            Vec::new(),
            3,
            3,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            Some(vec![SemanticVote {
                file_path: first.results[0].file_path.clone(),
                id: first.results[0].id,
                relevant: true,
            }]),
            Some("voted".to_owned()),
            Some(ResultsOrder::Generation),
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap();
    assert!(voted.session_restarted);
    assert_eq!(ids(&voted), expected()[..3]);
    let independent_next = ordered(&engine, 3, ResultsOrder::Generation, "independent");
    assert!(!independent_next.session_restarted);
    assert_eq!(ids(&independent), expected()[..3]);
    assert_eq!(ids(&independent_next), expected()[3..6]);
}

#[test]
fn grouped_representatives_and_their_members_remain_paired() {
    let (engine, _root) = fixture(true);
    let original = semantic_mock::search(
        &engine,
        QUERY,
        10_000,
        0,
        SemanticLexicalMode::Exact,
        0,
        SemanticRetrievalMode::Hybrid,
        Some(SemanticGroupingMode::SameSection),
    );
    let mut all = Vec::new();
    loop {
        let page = engine
            .search_semantic_ordered(
                QUERY.to_owned(),
                Vec::new(),
                3,
                all.len() as u32,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::Hybrid,
                Some(SemanticGroupingMode::SameSection),
                false,
                false,
                None,
                None,
                Some("groups".to_owned()),
                Some(ResultsOrder::Generation),
                &SemanticCancellationToken::new(),
                None,
            )
            .unwrap();
        assert_eq!(page.group_count, Some(BOOKS));
        for item in &page.results {
            assert_eq!(item.merged_count, 2);
            assert_eq!(item.merged.len(), 1);
            assert_eq!(item.file_path, item.merged[0].file_path);
            assert_eq!(item.id >> 32, item.merged[0].id >> 32);
            let representative = original
                .results
                .iter()
                .find(|original| original.file_path == item.file_path)
                .unwrap();
            assert_eq!(item.id, representative.id);
            assert_eq!(item.merged[0].id, representative.merged[0].id);
            all.push(item.id);
        }
        if !page.has_more {
            break;
        }
    }
    assert_eq!(
        all.iter().map(|id| id >> 32).collect::<Vec<_>>(),
        expected()
            .into_iter()
            .step_by(2)
            .map(|id| id >> 32)
            .collect::<Vec<_>>()
    );
}

#[test]
fn oversized_next_window_is_not_truncated_if_the_capped_scan_exhausts_results() {
    let root = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(root.path().to_str().unwrap());
    // The first window is 6001; the next requests 12002 but is capped at 10000.
    // All 7500 lexical results fit in that final scan.
    for line in 0..7500 {
        engine
            .add_document(
                line,
                "ספר",
                "סימן",
                "/ספרים",
                QUERY,
                u64::from(line),
                false,
                "/large.txt",
                None,
                None,
            )
            .unwrap();
    }
    engine.commit().unwrap();
    semantic_mock::configure(&mut engine, &root);
    let page = engine
        .search_semantic_ordered(
            QUERY.to_owned(),
            Vec::new(),
            3000,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::LexicalOnly,
            None,
            false,
            false,
            None,
            None,
            Some("exhausted-below-cap".to_owned()),
            Some(ResultsOrder::Generation),
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap();
    assert_eq!(page.lexical_total_count, 7500);
    assert_eq!(page.results.len(), 3000);
    assert!(!page.candidate_window_truncated);
    assert!(page.has_more);
}

#[test]
fn exact_candidate_cap_is_reported_when_collection_is_not_exhausted() {
    let root = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(root.path().to_str().unwrap());
    for line in 0..10_001 {
        engine
            .add_document(
                line,
                "ספר",
                "סימן",
                "/ספרים",
                QUERY,
                u64::from(line),
                false,
                "/large.txt",
                None,
                None,
            )
            .unwrap();
    }
    engine.commit().unwrap();
    semantic_mock::configure(&mut engine, &root);
    // 312 -> initial window 625 -> 1,250 -> ... -> exactly 10,000.
    let page = engine
        .search_semantic_ordered(
            QUERY.to_owned(),
            Vec::new(),
            312,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::LexicalOnly,
            None,
            false,
            false,
            None,
            None,
            Some("cap".to_owned()),
            Some(ResultsOrder::Generation),
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap();
    assert_eq!(page.results.len(), 312);
    assert_eq!(page.lexical_total_count, 10_001);
    assert!(page.candidate_window_truncated);
    assert!(!page.counts_are_exact);
    assert!(page.has_more);
}

#[test]
fn an_ordered_search_observes_cancellation_before_collection() {
    let (engine, _root) = fixture(true);
    let token = SemanticCancellationToken::new();
    token.cancel();
    let result = engine.search_semantic_ordered(
        QUERY.to_owned(),
        Vec::new(),
        3,
        0,
        SemanticLexicalMode::Exact,
        0,
        SemanticRetrievalMode::Hybrid,
        None,
        false,
        false,
        None,
        None,
        Some("cancelled".to_owned()),
        Some(ResultsOrder::Generation),
        &token,
        None,
    );
    assert!(matches!(result, Err(error) if error.kind == SemanticErrorKind::Cancelled));
    assert_eq!(
        ids(&ordered(&engine, 0, ResultsOrder::Generation, "cancelled")),
        expected()[..3]
    );
}
