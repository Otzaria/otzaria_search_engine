use search_engine::api::search_engine::{
    BookLineRange, ResultsOrder, SearchEngine, SearchScope, TextStorage,
};
use std::collections::HashMap;
use tempfile::TempDir;

fn fixture(text: &str) -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine
        .add_text_book(
            "ספר".into(),
            "/א".into(),
            "id:7".into(),
            text.into(),
            None,
            TextStorage::InIndex,
            None,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    (engine, dir)
}

fn range(start: u32, end: u32) -> Vec<BookLineRange> {
    vec![BookLineRange {
        file_path: "id:7".into(),
        start,
        end: Some(end),
    }]
}

fn search(
    engine: &SearchEngine,
    query: &str,
    alts: HashMap<u32, Vec<String>>,
    facets: &[&str],
    bold: bool,
    vocalized: bool,
    ranges: Option<Vec<BookLineRange>>,
) -> Vec<u64> {
    engine
        .search_advanced(
            query.into(),
            String::new(),
            facets.iter().map(|s| (*s).to_string()).collect(),
            100,
            0,
            0,
            0,
            HashMap::new(),
            HashMap::new(),
            alts,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            ResultsOrder::Catalogue,
            vocalized,
            false,
            SearchScope::WordDistance,
            SearchScope::WordDistance,
            None,
            None,
            None,
            None,
            None,
            Some(bold),
            ranges,
        )
        .unwrap()
        .iter()
        .map(|hit| hit.segment)
        .collect()
}

#[test]
fn alternatives_cache_isolated_by_range_with_root_empty_and_bold_scopes() {
    for facets in [&[][..], &["/"][..], &["/א"][..]] {
        for first in [false, true] {
            let (engine, _dir) = fixture("<b>מלך</b>\n<b>שר</b>\nמלך");
            let alts = HashMap::from([(0, vec!["מלך".to_string()])]);
            let a = range(0, 1);
            let b = range(1, 2);
            let pair = if first {
                [(a.clone(), 0), (b.clone(), 1)]
            } else {
                [(b.clone(), 1), (a.clone(), 0)]
            };
            for (selected, expected) in pair {
                assert_eq!(
                    search(
                        &engine,
                        "שר",
                        alts.clone(),
                        facets,
                        true,
                        false,
                        Some(selected)
                    ),
                    [expected]
                );
            }
            assert_eq!(
                search(&engine, "שר", alts.clone(), facets, true, false, None),
                [0, 1]
            );
            assert_eq!(
                search(&engine, "שר", alts.clone(), facets, false, false, None),
                [0, 1, 2]
            );
            assert_eq!(
                search(&engine, "שר", alts, facets, true, false, Some(a)),
                [0]
            );
        }
    }
}

#[test]
fn vocalized_alternatives_cache_isolated_by_range() {
    let (engine, _dir) = fixture("מֶלֶךְ\nשַׂר");
    let alts = HashMap::from([(0, vec!["מֶלֶךְ".to_string()])]);
    for (selected, expected) in [(range(0, 1), 0), (range(1, 2), 1), (range(0, 1), 0)] {
        assert_eq!(
            search(
                &engine,
                "שַׂר",
                alts.clone(),
                &[],
                false,
                true,
                Some(selected)
            ),
            [expected]
        );
    }
}

#[test]
fn bold_cross_line_phrase_respects_both_edges_of_range() {
    let (engine, _dir) = fixture("<b>מלך</b>\n<b>שר</b>\n<b>מלך שר</b>");
    for (selected, expected) in [
        (range(0, 1), vec![]),
        (range(0, 2), vec![0]),
        (range(2, 3), vec![2]),
        (range(0, 2), vec![0]),
    ] {
        assert_eq!(
            search(
                &engine,
                "מלך שר",
                HashMap::new(),
                &["/"],
                true,
                false,
                Some(selected)
            ),
            expected
        );
    }
}
