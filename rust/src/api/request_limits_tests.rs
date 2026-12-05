//! Page bounds and query budgets on every lexical search path (issue #106, task 06).
use super::*;
use crate::request_limits::{InvalidSearchArgument, Page, MAX_EXPANSIONS};
use tempfile::TempDir;

const LIMITS: [u32; 6] = [0, 1, 20_000, 100_000, 100_001, u32::MAX];
const OFFSETS: [u32; 5] = [0, 1, 19_999, 999_999, u32::MAX];
const LINES: usize = 30;

fn engine(lines: usize) -> (SearchEngine, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    for i in 0..lines {
        let text = if i % 3 == 0 {
            "שלום עולם ומלואו"
        } else {
            "שלום עולם"
        };
        engine
            .add_document(
                i as u32,
                "ספר",
                "ref",
                "/root",
                text,
                i as u64,
                false,
                &format!("/root/book{}", i % 4),
                Some((i / 5) as u32),
                None,
            )
            .unwrap();
    }
    engine.commit().unwrap();
    (engine, dir)
}

fn invalid(err: &anyhow::Error) -> bool {
    err.downcast_ref::<InvalidSearchArgument>().is_some()
        && err
            .to_string()
            .starts_with(InvalidSearchArgument::MESSAGE_PREFIX)
}

fn ids(results: &[SearchResult]) -> Vec<u64> {
    results.iter().map(|r| r.id).collect()
}

fn page_of(all: &[u64], limit: u32, offset: u32) -> Vec<u64> {
    let start = (offset as usize).min(all.len());
    let end = (offset as usize)
        .saturating_add(limit as usize)
        .min(all.len());
    all[start..end].to_vec()
}

fn exact(
    engine: &SearchEngine,
    limit: u32,
    offset: u32,
    grouping: Option<ResultGrouping>,
) -> Result<Vec<SearchResult>> {
    engine.search_exact(
        "שלום עולם".into(),
        vec![],
        limit,
        offset,
        ResultsOrder::Catalogue,
        false,
        false,
        grouping,
        None,
        None,
        None,
    )
}

fn advanced(engine: &SearchEngine, limit: u32, offset: u32) -> Result<SearchPageResult> {
    engine.search_and_count_advanced(
        "שלום עולם".into(),
        String::new(),
        vec![],
        limit,
        offset,
        0,
        0,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        ResultsOrder::Relevance,
        false,
        false,
        SearchScope::WordDistance,
        SearchScope::WordDistance,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

fn fuzzy(engine: &SearchEngine, limit: u32, offset: u32) -> Result<Vec<SearchResult>> {
    engine.search_fuzzy(
        "שלום".into(),
        vec![],
        limit,
        offset,
        1,
        ResultsOrder::Generation,
        false,
        false,
        None,
        None,
        None,
        None,
    )
}

fn string_api(engine: &SearchEngine, limit: u32, offset: u32) -> Result<Vec<SearchResult>> {
    engine.search(
        vec!["שלום".into()],
        vec![],
        limit,
        offset,
        0,
        64,
        ResultsOrder::Catalogue,
        None,
        None,
        None,
    )
}

/// The counts event and the hits of the combined stream.
fn stream(
    engine: &SearchEngine,
    limit: u32,
    offset: u32,
    grouping: Option<ResultGrouping>,
) -> Result<(Vec<SearchStreamUpdate>, Vec<u64>)> {
    let mut updates = Vec::new();
    engine.exact_stream_into(
        "שלום עולם".into(),
        limit,
        offset,
        ResultsOrder::Catalogue,
        grouping,
        7,
        None,
        &mut |update| {
            updates.push(update);
            true
        },
    )?;
    let hits = updates.iter().flat_map(|u| ids(&u.results)).collect();
    Ok((updates, hits))
}

fn user_regex(
    engine: &SearchEngine,
    pattern: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<UserRegexStreamUpdate>> {
    let mut updates = Vec::new();
    engine.user_regex_stream_into(
        pattern,
        &[],
        limit,
        offset,
        &ResultsOrder::Catalogue,
        7,
        &Arc::default(),
        &mut |update| {
            updates.push(update);
            true
        },
        false,
        &Arc::default(),
    )?;
    Ok(updates)
}

/// Every lexical page path, cold and then from the caches: a page within the bounds is
/// the exact slice of all hits, and one beyond them fails with the stable error.
fn assert_matrix(engine: &SearchEngine, hits: usize) {
    let all_exact = ids(&exact(engine, 1_000, 0, None).unwrap());
    let all_advanced = ids(&advanced(engine, 1_000, 0).unwrap().results);
    let all_fuzzy = ids(&fuzzy(engine, 1_000, 0).unwrap());
    let all_string = ids(&string_api(engine, 1_000, 0).unwrap());
    let all_grouped = ids(&exact(engine, 1_000, 0, Some(ResultGrouping::SameSection)).unwrap());
    let all_identical = ids(&exact(engine, 1_000, 0, Some(ResultGrouping::IdenticalText)).unwrap());
    assert_eq!(all_exact.len(), hits);
    for limit in LIMITS {
        for offset in OFFSETS {
            let valid = Page::new(limit, offset).is_ok();
            for pass in ["cold", "warm"] {
                let case = format!("limit {limit} offset {offset} ({pass})");
                let check = |result: Result<Vec<u64>>, all: &[u64], path: &str| match result {
                    Ok(got) => {
                        assert!(valid, "{path} {case}: served a page beyond the bounds");
                        assert_eq!(got, page_of(all, limit, offset), "{path} {case}");
                    }
                    Err(err) => assert!(!valid && invalid(&err), "{path} {case}: {err:#}"),
                };
                check(
                    exact(engine, limit, offset, None).map(|r| ids(&r)),
                    &all_exact,
                    "exact",
                );
                check(
                    exact(engine, limit, offset, Some(ResultGrouping::SameSection))
                        .map(|r| ids(&r)),
                    &all_grouped,
                    "grouped",
                );
                check(
                    exact(engine, limit, offset, Some(ResultGrouping::IdenticalText))
                        .map(|r| ids(&r)),
                    &all_identical,
                    "identical",
                );
                check(
                    fuzzy(engine, limit, offset).map(|r| ids(&r)),
                    &all_fuzzy,
                    "fuzzy",
                );
                check(
                    string_api(engine, limit, offset).map(|r| ids(&r)),
                    &all_string,
                    "string",
                );
                match advanced(engine, limit, offset) {
                    Ok(page) => {
                        assert!(valid, "advanced {case}");
                        assert_eq!(page.total_count as usize, hits, "advanced {case}");
                        assert_eq!(
                            ids(&page.results),
                            page_of(&all_advanced, limit, offset),
                            "advanced {case}"
                        );
                    }
                    Err(err) => assert!(!valid && invalid(&err), "advanced {case}: {err:#}"),
                }
                for grouping in [None, Some(ResultGrouping::SameSection)] {
                    match stream(engine, limit, offset, grouping) {
                        Ok((updates, got)) => {
                            assert!(valid, "stream {case}");
                            assert_eq!(updates[0].total_count, Some(hits as u32), "{case}");
                            let books: u32 =
                                updates[0].book_counts.as_ref().unwrap().values().sum();
                            assert_eq!(books as usize, hits, "stream {case}");
                            let all = if grouping.is_some() {
                                &all_grouped
                            } else {
                                &all_exact
                            };
                            assert_eq!(got, page_of(all, limit, offset), "stream {case}");
                            if limit == 0 {
                                assert_eq!(updates.len(), 1, "counts only: {case}");
                            }
                        }
                        Err(err) => assert!(!valid && invalid(&err), "stream {case}: {err:#}"),
                    }
                }
                for pattern in ["/שלו.?/"] {
                    match user_regex(engine, pattern, limit, offset) {
                        Ok(updates) => {
                            assert!(valid, "user regex {pattern} {case}");
                            let got: usize = updates.iter().map(|u| u.results.len()).sum();
                            assert_eq!(
                                got,
                                page_of(&all_exact, limit, offset).len(),
                                "user regex {pattern} {case}"
                            );
                        }
                        Err(err) => {
                            assert!(
                                !valid && invalid(&err),
                                "user regex {pattern} {case}: {err:#}"
                            )
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn every_page_path_serves_valid_pages_and_refuses_the_rest() {
    let (engine, _dir) = engine(LINES);
    assert_matrix(&engine, LINES);
}

#[test]
fn an_empty_index_serves_empty_pages_and_refuses_the_same_bounds() {
    let (engine, _dir) = engine(0);
    assert_matrix(&engine, 0);
}

#[test]
fn a_zero_limit_on_a_cold_cache_counts_without_ranking() {
    // Once a panic in Tantivy (`TopDocs::with_limit(0)`), on every ungrouped path.
    let (engine, _dir) = engine(LINES);
    assert!(exact(&engine, 0, 0, None).unwrap().is_empty());
    let (updates, hits) = stream(&engine, 0, 5, None).unwrap();
    assert!(hits.is_empty());
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].total_count, Some(LINES as u32));
    // The counts-only page cached no ranking, so the next page still ranks its hits.
    assert_eq!(exact(&engine, 10, 0, None).unwrap().len(), 10);
    let (updates, hits) = stream(&engine, 10, 25, None).unwrap();
    assert_eq!(hits.len(), 5);
    assert_eq!(updates[0].total_count, Some(LINES as u32));
    // Now from the cache.
    let (updates, _) = stream(&engine, 0, 0, None).unwrap();
    assert_eq!(updates[0].total_count, Some(LINES as u32));
}

#[test]
fn the_page_cache_serves_the_deepest_pages_without_overflowing() {
    let cache = crate::page_cache::PageCache::default();
    let key = crate::page_cache::PageKey::new(1, 0, &tantivy::query::AllQuery).unwrap();
    let addresses: Vec<DocAddress> = (0..3).map(|doc| DocAddress::new(0, doc)).collect();
    cache.store_ranked(key, 0, addresses.clone(), 400);
    let page = cache.page(&key, 0, u32::MAX, u32::MAX).unwrap();
    assert!(page.addresses.is_empty());
    assert_eq!(
        cache.page(&key, 0, 1, u32::MAX).unwrap().addresses,
        &addresses[1..]
    );
}

#[test]
fn an_external_max_expansions_cannot_lift_the_collection_cap() {
    let (engine, _dir) = engine(LINES);
    let count = |max_expansions| {
        engine
            .count_with_status(vec!["של.*".into()], &[], 0, max_expansions, None)
            .unwrap()
    };
    let capped = count(MAX_EXPANSIONS);
    let huge = count(u32::MAX);
    assert_eq!(
        (huge.count, huge.truncated),
        (capped.count, capped.truncated)
    );
    assert_eq!(huge.count, LINES as u32);
    // The budget the collection ran with, as its cache key records it.
    let budgets: Vec<u32> = engine
        .term_cache
        .lock()
        .unwrap()
        .iter()
        .map(|(key, _)| key.max_expansions)
        .collect();
    assert!(!budgets.is_empty());
    assert!(budgets.iter().all(|&budget| budget == MAX_EXPANSIONS));
    // A phrase compiles under the same bound.
    let phrase = engine
        .count_with_status(vec!["של.*".into(), "עול.*".into()], &[], 0, u32::MAX, None)
        .unwrap();
    assert_eq!(phrase.count, LINES as u32);
}

#[test]
fn string_api_query_components_are_bounded() {
    let (engine, _dir) = engine(LINES);
    let terms = |n| vec!["שלום".to_string(); n];
    let max = crate::request_limits::MAX_QUERY_TERMS;
    let err = engine
        .count_with_status(terms(max + 1), &[], 0, 64, None)
        .err()
        .unwrap();
    assert!(invalid(&err), "{err:#}");
    let long = "א".repeat(crate::request_limits::MAX_TERM_CHARS + 1);
    let err = engine
        .count_with_status(vec![long], &[], 0, 64, None)
        .err()
        .unwrap();
    assert!(invalid(&err), "{err:#}");
    assert_eq!(
        engine
            .count_with_status(terms(2), &[], 0, 64, None)
            .unwrap()
            .count,
        0,
        "a phrase of a repeated word still runs"
    );
}
