use crate::api::search_engine::*;
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

fn engine(books: &[(&str, &str, String)]) -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    for (number, (path, facet, text)) in books.iter().enumerate() {
        engine
            .add_text_book_placed(
                format!("ספר {number}"),
                (*facet).into(),
                (*path).into(),
                number as u32,
                5,
                text.clone(),
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
    }
    engine.commit().unwrap();
    (engine, dir)
}

fn range(path: &str, start: u32, end: Option<u32>) -> BookLineRange {
    BookLineRange {
        file_path: path.into(),
        start,
        end,
    }
}

#[test]
fn semantic_entry_points_cancel_before_invalid_ranges_are_normalized() {
    use crate::search_cancellation::{cancelling_at, SearchCheckpoint};
    let (engine, _dir) = engine(&[("id:7", "/א", "מחט".into())]);
    let bad = || Some(vec![range("id:7", 3, Some(2))]);
    let token = SemanticCancellationToken::new();
    token.cancel();
    let check = |result: Result<SemanticSearchResponse, SemanticError>,
                 points: Vec<SearchCheckpoint>| {
        assert_eq!(result.err().unwrap().kind, SemanticErrorKind::Cancelled);
        assert_eq!(points, [SearchCheckpoint::Start]);
    };
    let (result, points) = cancelling_at(None, || {
        engine.search_semantic_voted(
            "מחט".into(),
            vec![],
            1,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            &[],
            &token,
            bad(),
        )
    });
    check(result, points);
    let (result, points) = cancelling_at(None, || {
        engine.search_semantic_ordered(
            "מחט".into(),
            vec![],
            1,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            None,
            None,
            None,
            &token,
            bad(),
        )
    });
    check(result, points);
    #[cfg(feature = "flutter-bridge")]
    {
        let (result, points) = cancelling_at(None, || {
            engine.search_semantic_with_pagination_session(
                "מחט".into(),
                vec![],
                1,
                0,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::Hybrid,
                None,
                false,
                false,
                None,
                None,
                None,
                &token,
                bad(),
            )
        });
        check(result, points);
    }
    let (result, points) = cancelling_at(None, || {
        engine.search_semantic_ordered(
            "מחט".into(),
            vec![],
            1,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            None,
            None,
            None,
            &SemanticCancellationToken::new(),
            None,
        )
    });
    assert!(result.is_ok());
    assert_eq!(
        points
            .iter()
            .filter(|&&p| p == SearchCheckpoint::Start)
            .count(),
        1
    );
}

#[test]
fn lexical_requests_cancel_before_invalid_ranges_are_normalized() {
    let (engine, _dir) = engine(&[("id:7", "/א", "מחט".into())]);
    let id = 7234;
    engine.cancel_lexical_search(id);
    let invalid = || Some(vec![range("id:7", 3, Some(2))]);
    let exact = engine
        .search_exact(
            "מחט".into(),
            vec![],
            10,
            0,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            Some(id),
            None,
            invalid(),
        )
        .err()
        .expect("cancelled search");
    assert!(exact
        .downcast_ref::<crate::lexical_cancellation::LexicalSearchCancelled>()
        .is_some());
    let fuzzy = engine
        .search_fuzzy(
            "מחט".into(),
            vec![],
            10,
            0,
            1,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            Some(id),
            None,
            invalid(),
        )
        .err()
        .expect("cancelled search");
    assert!(fuzzy
        .downcast_ref::<crate::lexical_cancellation::LexicalSearchCancelled>()
        .is_some());
    let count = engine
        .count_exact_with_status(
            "מחט".into(),
            vec![],
            false,
            false,
            Some(id),
            None,
            invalid(),
        )
        .err()
        .unwrap();
    assert!(count
        .downcast_ref::<crate::lexical_cancellation::LexicalSearchCancelled>()
        .is_some());
}

#[test]
fn user_regex_counts_cancel_before_invalid_ranges_are_normalized() {
    let (engine, _dir) = engine(&[("id:7", "/א", "מחט".into())]);
    let token = UserRegexCancellationToken::new();
    token.cancel();
    let bad = || Some(vec![range("id:7", 3, Some(2))]);
    for error in [
        engine
            .count_user_regex("/מחט/".into(), vec![], &token, None, bad())
            .err()
            .unwrap(),
        engine
            .count_by_book_user_regex("/מחט/".into(), vec![], &token, None, bad())
            .err()
            .unwrap(),
        engine
            .get_facet_counts_user_regex("/מחט/".into(), vec![], "/".into(), &token, None, bad())
            .err()
            .unwrap(),
    ] {
        assert!(error.to_string().contains(crate::user_regex::CANCELLED));
    }
    let invalid_regex = engine
        .count_user_regex("/[/".into(), vec![], &token, None, bad())
        .err()
        .unwrap();
    assert!(!invalid_regex
        .to_string()
        .contains(crate::user_regex::CANCELLED));
}

fn exact(
    engine: &SearchEngine,
    query: &str,
    ranges: Vec<BookLineRange>,
    limit: u32,
    offset: u32,
) -> Vec<SearchResult> {
    engine
        .search_exact(
            query.into(),
            vec![],
            limit,
            offset,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            None,
            None,
            Some(ranges),
        )
        .unwrap()
}

fn advanced(
    engine: &SearchEngine,
    query: &str,
    negative: &str,
    scope: SearchScope,
    ranges: Vec<BookLineRange>,
) -> Vec<SearchResult> {
    engine
        .search_advanced(
            query.into(),
            negative.into(),
            vec![],
            100,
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
            scope,
            SearchScope::SameSection,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(ranges),
        )
        .unwrap()
}

fn regex(
    engine: &SearchEngine,
    query: &str,
    ranges: Vec<BookLineRange>,
) -> (Vec<SearchResult>, u32) {
    let mut results = Vec::new();
    let mut total = None;
    engine
        .user_regex_stream_into(
            query,
            &[],
            100,
            0,
            &ResultsOrder::Catalogue,
            2,
            &Arc::default(),
            &mut |update| {
                results.extend(update.results);
                total = update.total_count.or(total);
                true
            },
            false,
            &crate::line_ranges::LineRanges::new(&ranges).unwrap(),
        )
        .unwrap();
    (results, total.unwrap())
}

#[test]
fn heading_range_filters_before_pagination_total_book_and_facet_counts() {
    let text = (0..100)
        .map(|i| format!("מחט מופע {i} בתוך הספר"))
        .collect::<Vec<_>>()
        .join("\n");
    let (engine, _dir) = engine(&[
        ("id:7", "/א", text.clone()),
        ("uid:7", "/ב", text.clone()),
        ("db:shelf:7", "/ג", text),
    ]);
    let ranges = vec![range("id:7", 40, Some(45))];
    let page = exact(&engine, "מחט", ranges.clone(), 2, 2);
    assert_eq!(
        page.iter()
            .map(|r| (r.file_path.as_str(), r.segment))
            .collect::<Vec<_>>(),
        [("id:7", 42), ("id:7", 43)]
    );
    assert_eq!(
        engine
            .count_exact(
                "מחט".into(),
                vec![],
                false,
                false,
                None,
                None,
                Some(ranges.clone()),
            )
            .unwrap(),
        5
    );
    assert_eq!(
        engine
            .count_by_book_exact(
                "מחט".into(),
                vec![],
                false,
                false,
                None,
                None,
                Some(ranges.clone()),
            )
            .unwrap(),
        HashMap::from([("id:7".into(), 5)])
    );
    let facets = engine
        .get_facet_counts_exact(
            "מחט".into(),
            vec![],
            "/".into(),
            false,
            false,
            None,
            Some(ranges),
        )
        .unwrap();
    assert_eq!(
        facets
            .iter()
            .map(|f| (f.path.as_str(), f.count))
            .collect::<Vec<_>>(),
        [("/א", 5)]
    );
}

#[test]
fn bold_scope_and_heading_ranges_intersect_before_counts_and_pagination() {
    let (engine, _dir) = engine(&[(
        "id:7",
        "/א",
        "<b>אור עולם</b>\nאור עולם\n<b>אור עולם</b>\n<b>אור עולם</b>".into(),
    )]);
    let selected = vec![range("id:7", 1, Some(3))];
    let page = engine
        .search_and_count_exact(
            "אור עולם".into(),
            vec![],
            1,
            0,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            None,
            Some(true),
            Some(selected.clone()),
        )
        .unwrap();
    assert_eq!(page.total_count, 1);
    assert_eq!(
        page.results.iter().map(|r| r.segment).collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(
        engine
            .count_exact(
                "אור עולם".into(),
                vec![],
                false,
                false,
                None,
                Some(true),
                Some(selected.clone())
            )
            .unwrap(),
        1
    );
    assert_eq!(
        engine
            .count_exact(
                "אור עולם".into(),
                vec![],
                false,
                false,
                None,
                Some(false),
                Some(selected)
            )
            .unwrap(),
        2
    );
}

#[test]
fn heading_ranges_union_overlap_intersect_facets_and_clear_without_leaking_cache() {
    let text = "מחט אחת\nמחט שתים\nמחט שלוש\nמחט ארבע".to_string();
    let (engine, _dir) = engine(&[("id:7", "/א", text.clone()), ("uid:7", "/ב", text)]);
    let ranges = vec![
        range("id:7", 1, Some(3)),
        range("id:7", 2, None),
        range("uid:7", 3, None),
    ];
    assert_eq!(exact(&engine, "מחט", ranges.clone(), 100, 0).len(), 4);
    assert_eq!(
        engine
            .count_exact(
                "מחט".into(),
                vec!["/ב".into()],
                false,
                false,
                None,
                None,
                Some(ranges),
            )
            .unwrap(),
        1
    );
    assert_eq!(exact(&engine, "מחט", vec![], 100, 0).len(), 8);
    assert!(exact(&engine, "מחט", vec![range("db:other:7", 0, None)], 100, 0).is_empty());
}

#[test]
fn heading_range_requires_both_sides_of_supported_cross_line_phrases() {
    let (engine, _dir) = engine(&[("id:7", "/א", "מילים לפני שמע\nישראל מילים אחרי".into())]);
    assert_eq!(
        exact(&engine, "שמע ישראל", vec![], 100, 0).len(),
        1,
        "the unfiltered fixture must match the cross-line phrase"
    );
    for (end, expected) in [(1, 0), (2, 1)] {
        let ranges = vec![range("id:7", 0, Some(end))];
        assert_eq!(
            exact(&engine, "שמע ישראל", ranges.clone(), 100, 0).len(),
            expected
        );
        assert_eq!(
            engine
                .count_exact(
                    "שמע ישראל".into(),
                    vec![],
                    false,
                    false,
                    None,
                    None,
                    Some(ranges.clone()),
                )
                .unwrap(),
            expected as u32,
        );
        assert_eq!(
            advanced(
                &engine,
                "שמע ישראל",
                "",
                SearchScope::WordDistance,
                ranges.clone()
            )
            .len(),
            expected
        );
        assert_eq!(regex(&engine, "/שמע ישראל/", ranges).0.len(), expected);
    }
    assert!(exact(
        &engine,
        "שמע ישראל",
        vec![range("id:7", 1, Some(2))],
        100,
        0
    )
    .is_empty());
}

#[test]
fn heading_range_fuzzy_matches_stay_in_the_allowed_lines() {
    let (engine, _dir) = engine(&[("id:7", "/א", "מילים לפני שמע\nישראל מילים אחרי".into())]);
    let search = |query: &str, ranges: Vec<BookLineRange>| {
        engine
            .search_fuzzy(
                query.into(),
                vec![],
                100,
                0,
                1,
                ResultsOrder::Catalogue,
                false,
                false,
                None,
                None,
                None,
                Some(ranges),
            )
            .unwrap()
    };
    // Fuzzy mode requires all words in one line; ranges preserve that contract.
    assert!(search("שמע ישראל", vec![]).is_empty());
    assert_eq!(search("ישרל", vec![]).len(), 1);
    assert!(search("ישרל", vec![range("id:7", 0, Some(1))]).is_empty());
    let found = search("ישרל", vec![range("id:7", 1, Some(2))]);
    assert_eq!(
        found
            .iter()
            .map(|result| result.segment)
            .collect::<Vec<_>>(),
        [1]
    );
}

#[test]
fn heading_range_constrains_same_section_intersection_and_negative_prepasses() {
    let (engine, _dir) = engine(&[("id:7", "/א", "ראשון\nנוסף".into())]);
    let narrow = vec![range("id:7", 0, Some(1))];
    let both = vec![range("id:7", 0, Some(2))];
    assert!(advanced(
        &engine,
        "ראשון נוסף",
        "",
        SearchScope::SameSection,
        narrow.clone()
    )
    .is_empty());
    assert_eq!(
        advanced(
            &engine,
            "ראשון נוסף",
            "",
            SearchScope::SameSection,
            both.clone()
        )
        .len(),
        2
    );
    assert_eq!(
        advanced(&engine, "ראשון", "נוסף", SearchScope::SameSection, narrow).len(),
        1
    );
    assert!(advanced(&engine, "ראשון", "נוסף", SearchScope::SameSection, both).is_empty());
}

#[test]
fn heading_range_changes_user_regex_line_cache_without_changing_facets() {
    let (engine, _dir) = engine(&[("id:7", "/א", "מחט אחת\nמחט שתים\nמחט שלוש".into())]);
    for (start, end, expected) in [
        (0, 3, vec![0, 1, 2]),
        (1, 2, vec![1]),
        (2, 3, vec![2]),
        (0, 3, vec![0, 1, 2]),
    ] {
        let (results, count) = regex(&engine, "/^מחט.*$/", vec![range("id:7", start, Some(end))]);
        assert_eq!(
            results.iter().map(|r| r.segment).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(count as usize, expected.len());
    }
}

#[test]
fn heading_range_is_preserved_by_smart_lexical_and_semantic_fallback_pages() {
    let (engine, _dir) = engine(&[("id:7", "/א", "מחט אחת\nמחט שתים\nמחט שלוש\nמחט ארבע".into())]);
    let ranges = vec![range("id:7", 1, Some(4))];
    let lexical = engine
        .search_smart_lexical(
            "מחט".into(),
            vec![],
            1,
            1,
            SemanticLexicalMode::Exact,
            1,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            None,
            Some(ranges.clone()),
        )
        .unwrap();
    assert_eq!(lexical.iter().map(|r| r.segment).collect::<Vec<_>>(), [2]);
    // A continuation must have a prior page, just like a semantic session.
    engine
        .search_semantic_ordered(
            "מחט".into(),
            vec![],
            1,
            0,
            SemanticLexicalMode::Exact,
            1,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            None,
            Some("range-fallback".into()),
            Some(ResultsOrder::Catalogue),
            &SemanticCancellationToken::new(),
            Some(ranges.clone()),
        )
        .unwrap();
    let semantic = engine
        .search_semantic_ordered(
            "מחט".into(),
            vec![],
            1,
            1,
            SemanticLexicalMode::Exact,
            1,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            None,
            Some("range-fallback".into()),
            Some(ResultsOrder::Catalogue),
            &SemanticCancellationToken::new(),
            Some(ranges),
        )
        .unwrap();
    assert_eq!(
        semantic
            .results
            .iter()
            .map(|r| r.segment)
            .collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(semantic.total_count, 3);
    assert!(semantic.fallback_reason.is_some());
}

#[test]
fn semantic_fallback_restarts_when_line_ranges_change() {
    let (engine, _dir) = engine(&[("id:7", "/א", "מחט אחת\nמחט שתים\nמחט שלוש\nמחט ארבע".into())]);
    let search = |offset, ranges| {
        engine
            .search_semantic_ordered(
                "מחט".into(),
                vec![],
                1,
                offset,
                SemanticLexicalMode::Exact,
                1,
                SemanticRetrievalMode::Hybrid,
                None,
                false,
                false,
                None,
                None,
                Some("fallback-range-change".into()),
                Some(ResultsOrder::Catalogue),
                &SemanticCancellationToken::new(),
                Some(ranges),
            )
            .unwrap()
    };
    let first = search(0, vec![range("id:7", 0, Some(4))]);
    assert!(!first.session_restarted);
    assert_eq!(first.results[0].segment, 0);
    let continuation = search(
        1,
        vec![range("id:7", 0, Some(2)), range("id:7", 2, Some(4))],
    );
    assert!(
        !continuation.session_restarted,
        "equivalent normalized ranges must keep the session"
    );
    assert_eq!(continuation.results[0].segment, 1);
    let changed = search(2, vec![range("id:7", 2, Some(4))]);
    assert!(changed.session_restarted);
    assert_eq!(changed.results[0].segment, 2);
    let next = search(1, vec![range("id:7", 2, Some(4))]);
    assert!(!next.session_restarted);
    assert_eq!(next.results[0].segment, 3);
}

type Hit = (String, String, u64, String, bool);

fn hits(results: Vec<SearchResult>) -> Vec<Hit> {
    results
        .into_iter()
        .map(|r| {
            (
                r.file_path,
                r.title,
                r.segment,
                r.text,
                r.continues_to_next_line,
            )
        })
        .collect()
}

/// Each book in its own segment: (title, topics, file path, catalogue order, text).
fn segmented_engine(books: &[(&str, &str, &str, u32, String)]) -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    for (title, topics, path, order, text) in books {
        engine
            .add_text_book_placed(
                (*title).into(),
                (*topics).into(),
                (*path).into(),
                *order,
                5,
                text.clone(),
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
    }
    (engine, dir)
}

/// Every lexical mode's hits for one scope, keyed by mode name.
fn scoped_hits(
    engine: &SearchEngine,
    facets: &[&str],
    ranges: &[BookLineRange],
    order: ResultsOrder,
) -> Vec<(&'static str, Vec<Hit>)> {
    let facets: Vec<String> = facets.iter().map(|f| (*f).into()).collect();
    let ranges = (!ranges.is_empty()).then(|| ranges.to_vec());
    let exact = |query: &str| {
        hits(
            engine
                .search_exact(
                    query.into(),
                    facets.clone(),
                    1000,
                    0,
                    order.clone(),
                    false,
                    false,
                    None,
                    None,
                    None,
                    ranges.clone(),
                )
                .unwrap(),
        )
    };
    let advanced = |query: &str, scope: SearchScope| {
        hits(
            engine
                .search_advanced(
                    query.into(),
                    "".into(),
                    facets.clone(),
                    1000,
                    0,
                    0,
                    0,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    order.clone(),
                    false,
                    false,
                    scope,
                    SearchScope::SameSection,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    ranges.clone(),
                )
                .unwrap(),
        )
    };
    let fuzzy = hits(
        engine
            .search_fuzzy(
                "מחת".into(),
                facets.clone(),
                1000,
                0,
                1,
                order.clone(),
                false,
                false,
                None,
                None,
                None,
                ranges.clone(),
            )
            .unwrap(),
    );
    let mut regex = Vec::new();
    engine
        .user_regex_stream_into(
            "/מחט \\d/",
            &facets,
            1000,
            0,
            &order,
            7,
            &Arc::default(),
            &mut |update| {
                regex.extend(update.results);
                true
            },
            false,
            &crate::line_ranges::LineRanges::new(ranges.as_deref().unwrap_or_default()).unwrap(),
        )
        .unwrap();
    vec![
        ("exact word", exact("מחט")),
        ("exact phrase", exact("מחט מחט")),
        ("cross-line", exact("שמע ישראל")),
        (
            "advanced distance",
            advanced("מחט מחט", SearchScope::WordDistance),
        ),
        (
            "advanced section",
            advanced("מחט שורה", SearchScope::SameSection),
        ),
        ("fuzzy", fuzzy),
        ("regex", hits(regex)),
    ]
}

fn library_text(book: &str) -> String {
    (0..12)
        .map(|i| {
            let repeats = "מחט ".repeat(i % 3 + 1);
            match i {
                4 => format!("{repeats}{i} שורה {book} שמע"),
                5 => format!("ישראל {repeats}{i} שורה {book}"),
                _ => format!("{repeats}{i} שורה {book}"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn whole_book_range_scopes_one_book_under_a_parent_facet_across_segments() {
    // The commentary sorts first and shares the facet; `uid:1` has the same title.
    let (engine, _dir) = segmented_engine(&[
        ("פירוש", "/א/ספר/פירוש", "id:2", 0, library_text("פירוש")),
        ("ספר", "/א/ספר", "id:1", 1, library_text("ספר")),
        ("ספר", "/א/ספר", "uid:1", 2, library_text("אחר")),
        ("שונה", "/ב", "id:3", 3, library_text("שונה")),
    ]);
    let whole = [range("id:1", 0, None)];
    for order in [ResultsOrder::Catalogue, ResultsOrder::Relevance] {
        let unscoped = scoped_hits(&engine, &["/א/ספר"], &[], order.clone());
        let with_facet = scoped_hits(&engine, &["/א/ספר"], &whole, order.clone());
        let range_only = scoped_hits(&engine, &[], &whole, order.clone());
        for (((mode, unscoped), (_, with_facet)), (_, range_only)) in
            unscoped.into_iter().zip(with_facet).zip(range_only)
        {
            let expected: Vec<Hit> = unscoped.into_iter().filter(|hit| hit.0 == "id:1").collect();
            assert!(!expected.is_empty(), "{mode}");
            assert_eq!(with_facet, expected, "{mode} {order:?}");
            assert_eq!(range_only, expected, "{mode} {order:?}");
            if matches!(order, ResultsOrder::Catalogue) {
                let segments: Vec<u64> = expected.iter().map(|hit| hit.2).collect();
                assert!(segments.is_sorted(), "{mode}: {segments:?}");
            }
        }
    }
    let count = |facets: Vec<String>| {
        engine
            .count_exact(
                "מחט".into(),
                facets,
                false,
                false,
                None,
                None,
                Some(whole.to_vec()),
            )
            .unwrap()
    };
    assert_eq!(count(vec![]), 12);
    assert_eq!(count(vec!["/א/ספר".into()]), 12);
}

#[test]
fn range_without_facets_matches_range_with_facets_at_line_and_cross_line_borders() {
    let (engine, _dir) = segmented_engine(&[
        ("פירוש", "/א/ספר/פירוש", "id:2", 0, library_text("פירוש")),
        ("ספר", "/א/ספר", "id:1", 1, library_text("ספר")),
        ("ספר", "/א/ספר", "uid:1", 2, library_text("אחר")),
    ]);
    // Line 4 continues onto line 5: an end of 5 drops the crossing hit, 6 keeps it.
    for ranges in [
        vec![range("id:1", 2, Some(5))],
        vec![range("id:1", 2, Some(6))],
        vec![range("id:1", 4, Some(5)), range("uid:1", 0, Some(3))],
        vec![range("id:1", 11, None), range("id:2", 0, Some(1))],
    ] {
        for order in [ResultsOrder::Catalogue, ResultsOrder::Relevance] {
            let with_facet = scoped_hits(&engine, &["/א"], &ranges, order.clone());
            let range_only = scoped_hits(&engine, &[], &ranges, order.clone());
            assert_eq!(with_facet, range_only, "{ranges:?} {order:?}");
        }
    }
    let crossing = |end| {
        let found = scoped_hits(
            &engine,
            &[],
            &[range("id:1", 4, Some(end))],
            ResultsOrder::Catalogue,
        );
        found[2]
            .1
            .iter()
            .map(|hit| (hit.2, hit.4))
            .collect::<Vec<_>>()
    };
    assert_eq!(crossing(5), []);
    assert_eq!(crossing(6), [(4, true)]);
}
