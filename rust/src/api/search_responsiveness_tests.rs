use super::*;
use tempfile::TempDir;

#[test]
fn empty_grouped_stream_pages_do_not_prepare_highlights() {
    let (engine, _dir) = fixture();
    let field = engine.schema.get_field("text").unwrap();
    for grouping in [ResultGrouping::SameSection, ResultGrouping::IdenticalText] {
        for (limit, offset, no_hits) in [(0, 0, false), (10, 10_000, false), (10, 0, true)] {
            let request = engine.lexical_cancellations.begin(None);
            let query: Box<dyn Query> = if no_hits {
                Box::new(EmptyQuery)
            } else {
                Box::new(AllQuery)
            };
            let mut updates = Vec::new();
            engine
                .run_search_stream_with_counts(
                    query,
                    |_| panic!("an empty page must not prepare highlights"),
                    field,
                    limit,
                    offset,
                    &ResultsOrder::Catalogue,
                    &HighlightConfig::default(),
                    50,
                    false,
                    Some(&grouping),
                    &request,
                    &mut |update| {
                        updates.push(update);
                        true
                    },
                )
                .unwrap();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].total_count, Some(if no_hits { 0 } else { 34 }));
            assert!(updates[0].results.is_empty());
        }
    }
}

fn fixture() -> (SearchEngine, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    for ordinal in 0..34 {
        engine
            .add_document(
                ordinal,
                "ספר לדוגמה",
                "סימן",
                "/root",
                "שלום עולם דברי תורה",
                ordinal as u64,
                false,
                "book.txt",
                Some(ordinal / 2),
                None,
            )
            .unwrap();
    }
    engine.commit().unwrap();
    (engine, dir)
}

fn exact(
    engine: &SearchEngine,
    offset: u32,
    grouping: Option<ResultGrouping>,
    request: Option<u32>,
) -> Result<Vec<SearchResult>> {
    engine.search_exact(
        "שלום".into(),
        vec![],
        10,
        offset,
        ResultsOrder::Catalogue,
        false,
        false,
        grouping,
        request,
        None,
        None,
    )
}

#[test]
fn lexical_handle_cancels_under_the_bridge_engine_write_lock() {
    let (engine, _dir) = fixture();
    let handle = engine.lexical_cancellation_handle();
    let engine = flutter_rust_bridge::RustAutoOpaqueNom::new(engine);
    let handle = flutter_rust_bridge::RustAutoOpaqueNom::new(handle);
    let writer = engine.blocking_write();
    handle.blocking_read().cancel(7);
    assert!(writer.lexical_cancellations.begin(Some(7)).check().is_err());
    drop(writer);
    let engine = engine.blocking_read();
    assert!(exact(&engine, 0, None, Some(7)).is_err());
    assert_eq!(exact(&engine, 0, None, Some(8)).unwrap().len(), 10);
}

#[test]
fn lexical_handle_retains_only_its_registry_and_never_cancels_another_engine() {
    let (engine, _dir) = fixture();
    let engine = Arc::new(engine);
    let weak = Arc::downgrade(&engine);
    let handle = engine.lexical_cancellation_handle();
    drop(engine);
    assert!(weak.upgrade().is_none());
    handle.cancel(7);
    let (other, _other_dir) = fixture();
    assert_eq!(exact(&other, 0, None, Some(7)).unwrap().len(), 10);
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn lexical_handle_interrupts_requests_with_every_bridge_worker_busy() {
    use flutter_rust_bridge::BaseThreadPool;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let (engine, _dir) = fixture();
    let engine = Arc::new(engine);
    let handle = engine.lexical_cancellation_handle();
    let pool = crate::frb_generated::FLUTTER_RUST_BRIDGE_HANDLER.thread_pool();
    let workers = pool.0.max_count();
    let start = Arc::new(std::sync::Barrier::new(workers + 1));
    let (ready_tx, ready_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    for _ in 0..workers {
        let engine = Arc::clone(&engine);
        let ready_tx = ready_tx.clone();
        let finished_tx = finished_tx.clone();
        let start = Arc::clone(&start);
        pool.execute(move || {
            let request = engine.lexical_cancellations.begin(Some(7));
            ready_tx.send(()).unwrap();
            start.wait();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !request.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            finished_tx.send(request.is_cancelled()).unwrap();
        });
    }
    for _ in 0..workers {
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    start.wait();
    handle.cancel(7);
    for _ in 0..workers {
        assert!(finished_rx.recv_timeout(Duration::from_secs(10)).unwrap());
    }
}

#[test]
fn non_streamed_pages_and_counts_respect_cancellation_and_leave_other_requests_usable() {
    let (engine, _dir) = fixture();
    engine.cancel_lexical_search(7);
    let errors = [
        exact(&engine, 0, None, Some(7)).err().unwrap(),
        exact(&engine, 10, Some(ResultGrouping::SameSection), Some(7))
            .err()
            .unwrap(),
        engine
            .search_and_count_exact(
                "שלום".into(),
                vec![],
                10,
                0,
                ResultsOrder::Catalogue,
                false,
                false,
                None,
                Some(7),
                None,
                None,
            )
            .err()
            .unwrap(),
        engine
            .search_fuzzy(
                "שלום".into(),
                vec![],
                10,
                10,
                1,
                ResultsOrder::Relevance,
                false,
                false,
                None,
                Some(7),
                None,
                None,
            )
            .err()
            .unwrap(),
        engine
            .search_and_count_fuzzy(
                "שלום".into(),
                vec![],
                10,
                0,
                1,
                ResultsOrder::Relevance,
                true,
                false,
                None,
                Some(7),
                None,
                None,
            )
            .err()
            .unwrap(),
        engine
            .search(
                vec!["שלום".into()],
                vec![],
                10,
                0,
                0,
                100,
                ResultsOrder::Catalogue,
                None,
                Some(7),
                None,
            )
            .err()
            .unwrap(),
        engine
            .search_and_count(
                vec!["שלום".into()],
                vec![],
                10,
                0,
                0,
                100,
                ResultsOrder::Catalogue,
                None,
                Some(7),
                None,
            )
            .err()
            .unwrap(),
        engine
            .search_advanced(
                "שלום".into(),
                String::new(),
                vec![],
                10,
                0,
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
                Some(7),
                None,
                None,
            )
            .err()
            .unwrap(),
        engine
            .search_and_count_advanced(
                "שלום".into(),
                String::new(),
                vec![],
                10,
                0,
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
                Some(7),
                None,
                None,
            )
            .err()
            .unwrap(),
        engine
            .generate_index_highlight_pattern(
                "שלום".into(),
                0,
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                None,
                Some(7),
                None,
            )
            .err()
            .unwrap(),
        engine
            .generate_index_fuzzy_highlight_pattern("שלום".into(), 1, Some(7), None)
            .err()
            .unwrap(),
    ];
    for error in errors {
        assert!(LexicalSearchCancelled::is(&error), "{error:?}");
    }
    assert_eq!(exact(&engine, 10, None, Some(8)).unwrap().len(), 10);
    assert_eq!(exact(&engine, 0, None, None).unwrap().len(), 10);
}

#[test]
fn grouped_stream_hydrates_requested_batches_and_caches_all_groups_for_pagination() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (engine, _dir) = fixture();
    let mut events = Vec::new();
    engine
        .exact_stream_into(
            "שלום".into(),
            100,
            0,
            ResultsOrder::Catalogue,
            Some(ResultGrouping::SameSection),
            50,
            None,
            &mut |event| {
                events.push(event);
                true
            },
        )
        .unwrap();
    assert_eq!(events[0].total_count, Some(34));
    assert_eq!(events[0].group_count, Some(17));
    assert_eq!(
        events
            .iter()
            .skip(1)
            .map(|event| event.results.len())
            .collect::<Vec<_>>(),
        vec![10, 7]
    );
    let streamed: Vec<_> = events.into_iter().flat_map(|event| event.results).collect();
    assert!(streamed
        .iter()
        .all(|result| result.merged_count == 2 && result.merged.len() == 1));
    assert_eq!(engine.grouped_cache.0.lock().unwrap().len(), 1);
    let page = exact(&engine, 10, Some(ResultGrouping::SameSection), None).unwrap();
    assert_eq!(
        page.iter().map(|result| result.id).collect::<Vec<_>>(),
        streamed[10..]
            .iter()
            .map(|result| result.id)
            .collect::<Vec<_>>()
    );
    engine.release_memory();
    assert_eq!(engine.grouped_cache.0.lock().unwrap().len(), 0);
    assert_eq!(
        exact(&engine, 10, Some(ResultGrouping::SameSection), None)
            .unwrap()
            .iter()
            .map(|result| result.id)
            .collect::<Vec<_>>(),
        page.iter().map(|result| result.id).collect::<Vec<_>>()
    );
}

#[test]
fn streamed_small_and_large_chunks_keep_the_paged_results_and_highlights() {
    let (engine, _dir) = fixture();
    let bits = |results: Vec<SearchResult>| {
        results
            .into_iter()
            .map(|result| {
                (
                    result.id,
                    result.segment,
                    result.file_path,
                    result.text,
                    result.text_status,
                    result.continues_to_next_line,
                    result.merged_count,
                    result
                        .merged
                        .into_iter()
                        .map(|sibling| (sibling.id, sibling.segment, sibling.file_path))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    for grouping in [None, Some(ResultGrouping::SameSection)] {
        let paged = engine
            .search_exact(
                "שלום".into(),
                vec![],
                100,
                0,
                ResultsOrder::Catalogue,
                false,
                false,
                grouping,
                None,
                None,
                None,
            )
            .unwrap();
        let mut streamed = Vec::new();
        engine
            .exact_stream_into(
                "שלום".into(),
                100,
                0,
                ResultsOrder::Catalogue,
                grouping,
                50,
                None,
                &mut |event| {
                    streamed.extend(event.results);
                    true
                },
            )
            .unwrap();
        assert_eq!(bits(streamed), bits(paged));
    }
}

#[test]
fn cancelling_after_counts_prevents_hydration_and_any_further_event() {
    let (engine, _dir) = fixture();
    let mut events = 0;
    let result = engine.exact_stream_into(
        "שלום".into(),
        100,
        0,
        ResultsOrder::Catalogue,
        None,
        50,
        Some(9),
        &mut |event| {
            events += 1;
            assert!(event.results.is_empty());
            engine.cancel_lexical_search(9);
            true
        },
    );
    assert!(LexicalSearchCancelled::is(&result.err().unwrap()));
    assert_eq!(events, 1);
    assert_eq!(exact(&engine, 0, None, Some(10)).unwrap().len(), 10);
}

#[test]
fn cancelling_during_highlight_preparation_discards_the_page() {
    let (engine, _dir) = fixture();
    let request = engine.lexical_cancellations.begin(Some(11));
    let result = request.scope(|| {
        engine.run_search(
            Box::new(AllQuery),
            |_| {
                engine.cancel_lexical_search(11);
                Ok(HighlightPlan::none())
            },
            engine.schema.get_field("text")?,
            10,
            0,
            &ResultsOrder::Catalogue,
            &HighlightConfig::default(),
            None,
        )
    });
    assert!(LexicalSearchCancelled::is(&result.err().unwrap()));
}

#[test]
fn search_snapshot_changes_only_when_search_inputs_change() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (mut engine, _dir) = fixture();
    let first = engine.search_snapshot();
    assert_eq!(engine.search_snapshot(), first);
    engine.index_reader.reload().unwrap();
    assert_eq!(engine.search_snapshot(), first);
    engine.release_memory();
    assert_eq!(engine.search_snapshot(), first);
    engine.set_magic_dictionary_path("missing-lexical.db".into());
    let dictionary = engine.search_snapshot();
    assert_ne!(dictionary, first);
    engine
        .set_book_order(vec![BookOrderEntry {
            file_path: "book.txt".into(),
            catalogue_order: 1,
            generation_order: 1,
        }])
        .unwrap();
    let ordered = engine.search_snapshot();
    assert_ne!(ordered, dictionary);
    engine
        .add_document(
            35, "ספר", "סימן", "/root", "שלום", 35, false, "book.txt", None, None,
        )
        .unwrap();
    engine.commit().unwrap();
    assert_ne!(engine.search_snapshot(), ordered);
}

#[test]
fn a_missing_snippet_is_bounded_and_escaped_instead_of_returning_the_full_line() {
    let (mut engine, _dir) = fixture();
    let text = "&value ".repeat(1_000);
    engine
        .add_document(
            100, "ספר", "סימן", "/root", &text, 100, false, "long.txt", None, None,
        )
        .unwrap();
    engine.commit().unwrap();
    let results = engine
        .run_search(
            Box::new(AllQuery),
            |_| Ok(HighlightPlan::none()),
            engine.schema.get_field("text").unwrap(),
            100,
            0,
            &ResultsOrder::Catalogue,
            &HighlightConfig {
                max_chars: 80,
                ..HighlightConfig::default()
            },
            None,
        )
        .unwrap();
    let long = results
        .iter()
        .find(|result| result.file_path == "long.txt")
        .unwrap();
    assert!(long.text.len() < 500, "{} bytes", long.text.len());
    assert!(long.text.contains("&amp;"));
}

#[test]
fn a_group_page_collected_before_memory_pressure_is_not_retained_after_it() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (engine, _dir) = fixture();
    let searcher = engine.index_reader.searcher();
    let query: Box<dyn Query> = Box::new(AllQuery);
    let key = engine
        .group_cache_key(
            &searcher,
            query.as_ref(),
            &ResultGrouping::SameSection,
            &ResultsOrder::Catalogue,
        )
        .unwrap();
    let page = engine
        .collect_grouped(
            &searcher,
            query.as_ref(),
            &ResultGrouping::SameSection,
            100,
            0,
            &ResultsOrder::Catalogue,
        )
        .unwrap();
    engine.release_memory();
    engine.grouped_cache.put(key, Arc::new(page), None);
    assert_eq!(engine.grouped_cache.0.lock().unwrap().len(), 0);
}

#[test]
fn releasing_memory_also_releases_idle_term_work_keys() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (engine, _dir) = fixture();
    engine
        .materialize_term_set(
            &["שלום".into()],
            &[],
            engine.schema.get_field("text").unwrap(),
            100,
            u64::MAX,
        )
        .unwrap();
    assert!(engine.term_work.retained_keys() > 0);
    engine.release_memory();
    assert_eq!(engine.term_work.retained_keys(), 0);
}

#[test]
fn user_regex_queries_cancel_after_term_materialization_and_before_collection() {
    let (engine, _dir) = fixture();
    for raw in ["/שלום/", "/שלום עולם/"] {
        let token = UserRegexCancellationToken::new();
        let searcher = engine.index_reader.searcher();
        let regex = SearchEngine::user_regex(raw).unwrap();
        let (query, _, _) = engine
            .user_regex_term_query(
                &searcher,
                &regex,
                &[],
                &token.flag,
                false,
                &std::sync::Arc::default(),
            )
            .unwrap();
        token.cancel();
        assert!(searcher.search(query.as_ref(), &Count).is_err());
        let error = SearchEngine::user_regex_checked(
            &token.flag,
            searcher.search(query.as_ref(), &BookCountCollector),
        )
        .unwrap_err();
        assert!(error.to_string().contains(crate::user_regex::CANCELLED));
        let mut collector = FacetCollector::for_field("topics");
        collector.add_facet("/root");
        assert!(SearchEngine::user_regex_checked(
            &token.flag,
            searcher.search(query.as_ref(), &collector)
        )
        .is_err());
    }
}

#[test]
fn user_regex_streams_stop_after_callback_cancellation_even_when_cached_or_empty() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (engine, _dir) = fixture();
    for raw in ["/שלום/", "/שלום עולם/", "/שלום .* תורה/"] {
        let warm = Arc::default();
        engine
            .user_regex_stream_into(
                raw,
                &[],
                100,
                0,
                &ResultsOrder::Catalogue,
                10,
                &warm,
                &mut |_| true,
                false,
                &std::sync::Arc::default(),
            )
            .unwrap();
        for limit in [0, 100] {
            if limit == 0
                && SearchEngine::user_regex(raw).unwrap().kind == crate::user_regex::RegexKind::Line
            {
                continue;
            }
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut events = Vec::new();
            engine
                .user_regex_stream_into(
                    raw,
                    &[],
                    limit,
                    0,
                    &ResultsOrder::Catalogue,
                    1,
                    &cancel,
                    &mut |event| {
                        if !event.results.is_empty() || (limit == 0 && event.total_count.is_some())
                        {
                            cancel.store(true, Ordering::Relaxed);
                        }
                        events.push(event);
                        true
                    },
                    false,
                    &std::sync::Arc::default(),
                )
                .unwrap();
            let final_event = events.last().unwrap();
            assert!(
                final_event.done && final_event.cancelled,
                "{raw}, limit={limit}"
            );
            assert_eq!(
                events
                    .iter()
                    .map(|event| event.results.len())
                    .sum::<usize>(),
                usize::from(limit > 0)
            );
        }
    }
}

#[test]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn failed_economy_reader_reload_restores_writer_and_explicit_mode() {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine.open_index_writer().unwrap();
    let original_heap = engine.writer_heap_size;
    let error = engine
        .set_economy_indexing_with_reload(true, |_| anyhow::bail!("injected reader reload failure"))
        .unwrap_err();
    assert!(error.to_string().contains("injected"));
    assert!(!engine.economy_indexing);
    assert_eq!(engine.writer_heap_size, original_heap);
    assert!(engine.index_writer.is_some());
    engine.set_economy_indexing(true).unwrap();
    let error = engine
        .set_economy_indexing_with_reload(false, |_| {
            anyhow::bail!("injected reader reload failure")
        })
        .unwrap_err();
    assert!(error.to_string().contains("injected"));
    assert!(engine.economy_indexing);
    assert_eq!(engine.writer_heap_size, ECONOMY_WRITER_HEAP_SIZE);
    assert!(engine.index_writer.is_some());
    engine.set_economy_indexing(false).unwrap();
}

#[test]
fn normal_fast_preparation_has_byte_and_line_safety_caps_and_document_spill() {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    let policy = engine.library_preparation_policy();
    assert!(SearchEngine::normal_fast_preparation("a\nb\n", policy));
    assert!(!SearchEngine::normal_fast_preparation(
        &"\n".repeat(65_536),
        policy
    ));
    assert!(!SearchEngine::normal_fast_preparation(
        &"x".repeat((32 << 20) + 1),
        policy
    ));
    let meta = TextBookMeta {
        title: "ספר".into(),
        topics: "/root".into(),
        file_path: "book.txt".into(),
        extra_facets: vec![],
        source_hash: 0,
    };
    engine.open_index_writer().unwrap();
    let text = "<h1>פרק</h1>\nשלום עולם\n".repeat(200);
    let memory = engine
        .prepare_text_book_fast(&meta, &text, TextStorage::InIndex, &[], policy, &|| false)
        .unwrap();
    let mut spilled = engine
        .prepare_text_book_fast(
            &meta,
            &text,
            TextStorage::InIndex,
            &[],
            PreparationPolicy {
                document_bytes: 1,
                ..policy
            },
            &|| false,
        )
        .unwrap();
    assert!(spilled.spooled_documents.is_some());
    let mut actual = Vec::new();
    spilled
        .for_each_document(|document| {
            actual.push(tantivy::Document::to_json(&document, &engine.schema));
            Ok(())
        })
        .unwrap();
    assert_eq!(
        actual,
        memory
            .documents
            .iter()
            .map(|document| tantivy::Document::to_json(document, &engine.schema))
            .collect::<Vec<_>>()
    );
    engine.set_economy_indexing(true).unwrap();
    assert!(!SearchEngine::normal_fast_preparation(
        "a\nb",
        engine.library_preparation_policy()
    ));
}

/// 60,000 hits over 40 books in three segments, with books that share an order and
/// scores that tie.
fn deep_fixture() -> (SearchEngine, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    let fillers = ["", " א", " א ב", " א ב ג", " א ב ג ד"];
    for ordinal in 0..60_000u32 {
        let book = ordinal % 40;
        let text = if ordinal % 3 == 0 {
            format!("שלום שלום{}", fillers[ordinal as usize % 5])
        } else {
            format!("שלום{}", fillers[ordinal as usize % 5])
        };
        engine
            .add_document(
                ordinal,
                "ספר",
                "סימן",
                "/root",
                &text,
                ordinal as u64,
                false,
                &format!("b{book}.txt"),
                None,
                None,
            )
            .unwrap();
        if ordinal % 20_000 == 19_999 {
            engine.commit().unwrap();
        }
    }
    engine
        .set_book_order(
            (0..40)
                .map(|book| BookOrderEntry {
                    file_path: format!("b{book}.txt"),
                    catalogue_order: book / 2,
                    generation_order: 40 - book,
                })
                .collect(),
        )
        .unwrap();
    (engine, dir)
}

fn shalom(engine: &SearchEngine) -> Box<dyn Query> {
    let voc = SearchText::new(false, false);
    engine
        .build_exact_query("שלום", &[], &voc, &Arc::default())
        .unwrap()
        .0
}

/// The whole ranking of `order`, and one page of it, both without the page cache.
fn uncached(
    engine: &SearchEngine,
    searcher: &Searcher,
    query: &dyn Query,
    order: &ResultsOrder,
    limit: usize,
    offset: usize,
) -> Vec<DocAddress> {
    let top = TopDocs::with_limit(limit).and_offset(offset);
    match engine.order_sort(order).unwrap().1 {
        Some(sort) => collect_ranked(
            searcher,
            query,
            top.order_by((sort, Order::Asc)),
            PageCounts::None,
            None,
        ),
        None => collect_ranked(
            searcher,
            query,
            top.order_by_score(),
            PageCounts::None,
            None,
        ),
    }
    .unwrap()
    .0
}

#[test]
fn deep_pages_walked_through_the_cache_equal_the_uncached_ranking() {
    let (mut engine, _dir) = deep_fixture();
    let orders = [
        ResultsOrder::Catalogue,
        ResultsOrder::Generation,
        ResultsOrder::Relevance,
    ];
    let searcher = engine.index_reader.searcher();
    let query = shalom(&engine);
    for order in &orders {
        let full = uncached(&engine, &searcher, &*query, order, 60_000, 0);
        assert_eq!(full.len(), 60_000);
        // The export's walk: 200 a page, through and past the cached depth.
        let mut walked = Vec::new();
        for offset in (0..60_000).step_by(200) {
            let page = engine
                .ranked_page(&searcher, &*query, 200, offset, order, PageCounts::Total)
                .unwrap();
            assert_eq!(page.total, 60_000);
            walked.extend(page.addresses);
        }
        assert_eq!(walked, full, "{order:?}");
        // Single pages at 1/10/100 and deep ones, each from a cold cache too.
        for (limit, offset) in [
            (50, 0),
            (50, 450),
            (50, 4_950),
            (100, 19_950),
            (100, 49_950),
            (200, 55_000),
            (100, 59_950),
            (100, 99_900),
        ] {
            let expected = uncached(&engine, &searcher, &*query, order, limit, offset as usize);
            let cached = engine
                .ranked_page(
                    &searcher,
                    &*query,
                    limit as u32,
                    offset,
                    order,
                    PageCounts::None,
                )
                .unwrap()
                .addresses;
            engine.page_cache.clear();
            let cold = engine
                .ranked_page(
                    &searcher,
                    &*query,
                    limit as u32,
                    offset,
                    order,
                    PageCounts::None,
                )
                .unwrap()
                .addresses;
            assert_eq!(cached, expected, "{order:?} {offset}");
            assert_eq!(cold, expected, "{order:?} {offset}");
        }
    }
    // A commit between pages: the next page ranks the new snapshot, and the old
    // snapshot's rankings are dropped.
    let order = &ResultsOrder::Catalogue;
    engine
        .ranked_page(&searcher, &*query, 200, 0, order, PageCounts::None)
        .unwrap();
    engine
        .add_document(
            60_000, "ספר", "סימן", "/root", "שלום", 0, false, "b0.txt", None, None,
        )
        .unwrap();
    engine.commit().unwrap();
    assert_eq!(engine.page_cache.len(), 0);
    let searcher = engine.index_reader.searcher();
    let query = shalom(&engine);
    let page = engine
        .ranked_page(&searcher, &*query, 200, 200, order, PageCounts::Total)
        .unwrap();
    assert_eq!(page.total, 60_001);
    assert_eq!(
        page.addresses,
        uncached(&engine, &searcher, &*query, order, 200, 200)
    );
}

#[test]
fn grouped_pages_concatenate_to_every_group_in_every_order() {
    let (engine, _dir) = deep_fixture();
    let searcher = engine.index_reader.searcher();
    let query = shalom(&engine);
    for order in [
        ResultsOrder::Catalogue,
        ResultsOrder::Generation,
        ResultsOrder::Relevance,
    ] {
        for grouping in [ResultGrouping::SameSection, ResultGrouping::IdenticalText] {
            let all = engine
                .collect_grouped(&searcher, &*query, &grouping, 100_000, 0, &order)
                .unwrap();
            let mut paged = Vec::new();
            for offset in (0..all.group_count + 200).step_by(200) {
                let page = engine
                    .collect_grouped(&searcher, &*query, &grouping, 200, offset, &order)
                    .unwrap();
                assert_eq!(
                    (page.group_count, page.raw_total),
                    (all.group_count, 60_000)
                );
                paged.extend(page.reps.into_iter().map(|rep| (rep.address, rep.count)));
            }
            let all: Vec<_> = all
                .reps
                .into_iter()
                .map(|rep| (rep.address, rep.count))
                .collect();
            assert_eq!(paged, all, "{order:?} {grouping:?}");
        }
    }
}

fn grouped_events(engine: &SearchEngine, offset: u32) -> Vec<SearchStreamUpdate> {
    let mut events = Vec::new();
    engine
        .exact_stream_into(
            "שלום".into(),
            10,
            offset,
            ResultsOrder::Catalogue,
            Some(ResultGrouping::SameSection),
            50,
            None,
            &mut |event| {
                events.push(event);
                true
            },
        )
        .unwrap();
    events
}

#[test]
fn a_grouped_stream_page_reuses_the_cached_groups_when_the_page_cache_lost_their_counts() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (engine, _dir) = fixture();
    let cached_page = |engine: &SearchEngine| {
        let cache = engine.grouped_cache.0.lock().unwrap();
        assert_eq!(cache.len(), 1);
        Arc::clone(&cache.iter().next().unwrap().1.page)
    };
    let summary = |events: &[SearchStreamUpdate]| {
        let counts = &events[0];
        let ids: Vec<_> = events
            .iter()
            .flat_map(|e| e.results.iter().map(|r| r.id))
            .collect();
        (
            counts.total_count,
            counts.group_count,
            counts.book_counts.clone(),
            ids,
        )
    };
    let first = summary(&grouped_events(&engine, 0));
    let expected = summary(&grouped_events(&engine, 5));
    let groups = cached_page(&engine);

    // The page cache evicted the counts: the groups' own copy answers.
    engine.page_cache.retain_snapshot(0);
    assert_eq!(engine.page_cache.len(), 0);
    assert_eq!(summary(&grouped_events(&engine, 5)), expected);
    assert!(Arc::ptr_eq(&groups, &cached_page(&engine)));

    // Groups cached by a paged call hold no counts: only the counts are collected.
    engine.release_memory();
    let searcher = engine.index_reader.searcher();
    let query = engine
        .build_exact_query("שלום", &[], &SearchText::new(false, false), &Arc::default())
        .unwrap()
        .0;
    engine
        .collect_grouped(
            &searcher,
            &*query,
            &ResultGrouping::SameSection,
            10,
            0,
            &ResultsOrder::Catalogue,
        )
        .unwrap();
    let groups = cached_page(&engine);
    assert_eq!(summary(&grouped_events(&engine, 5)), expected);
    assert!(Arc::ptr_eq(&groups, &cached_page(&engine)));
    assert_eq!(engine.page_cache.len(), 1);
    assert_eq!(summary(&grouped_events(&engine, 0)), first);
}

#[test]
fn counts_that_do_not_fit_beside_the_groups_are_left_out() {
    let (engine, _dir) = fixture();
    let searcher = engine.index_reader.searcher();
    let key = engine
        .group_cache_key(
            &searcher,
            &AllQuery,
            &ResultGrouping::SameSection,
            &ResultsOrder::Catalogue,
        )
        .unwrap();
    let page = Arc::new(GroupedPage {
        reps: Vec::new(),
        group_count: 0,
        raw_total: 0,
        truncated: false,
    });
    let huge: HashMap<String, u32> = (0..200_000)
        .map(|book| (format!("/a long path to one of many books/{book:0>40}"), 1))
        .collect();
    assert!(page_cache::book_counts_bytes(&huge) > GROUP_CACHE_BYTES);
    engine
        .grouped_cache
        .put(key, Arc::clone(&page), Some(Arc::new(huge)));
    let (kept, counts) = engine.grouped_cache.get(&key).unwrap();
    assert!(Arc::ptr_eq(&kept, &page));
    assert!(counts.is_none());
}

#[test]
fn optimize_and_commit_drop_only_the_cached_searches_of_replaced_snapshots() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine.set_bulk_indexing(true).unwrap();
    for ordinal in 0..12 {
        engine
            .add_document(
                ordinal,
                "ספר",
                "סימן",
                "/root",
                "שלום עולם",
                0,
                false,
                "book.txt",
                Some(ordinal),
                None,
            )
            .unwrap();
        engine.commit().unwrap();
    }
    assert!(engine.get_segment_count().unwrap() as usize > MAX_SEGMENTS_AFTER_OPTIMIZE);
    grouped_events(&engine, 0);
    exact(&engine, 0, None, None).unwrap();
    let cached = engine.page_cache.len();
    assert!(cached > 0);
    // A commit that changed no segment keeps them.
    let snapshot = |engine: &SearchEngine| page_cache::snapshot_of(&engine.index_reader.searcher());
    let before = snapshot(&engine);
    engine.commit().unwrap();
    // It may still reorder the segments, which renumbers every address.
    let kept = if snapshot(&engine) == before {
        cached
    } else {
        0
    };
    assert_eq!(engine.page_cache.len(), kept);
    assert_eq!(engine.grouped_cache.0.lock().unwrap().len(), kept.min(1));
    grouped_events(&engine, 0);
    exact(&engine, 0, None, None).unwrap();
    engine.set_bulk_indexing(false).unwrap();
    engine.optimize().unwrap();
    assert!(engine.get_segment_count().unwrap() as usize <= MAX_SEGMENTS_AFTER_OPTIMIZE);
    assert_eq!(engine.page_cache.len(), 0);
    assert_eq!(engine.grouped_cache.0.lock().unwrap().len(), 0);
    assert_eq!(exact(&engine, 0, None, None).unwrap().len(), 10);
}

#[test]
fn a_cold_stream_prepares_highlights_beside_the_index_pass_in_the_request_scope() {
    let (engine, _dir) = fixture();
    let field = engine.schema.get_field("text").unwrap();
    let run = |id: u32, cancel: bool| {
        let request = engine.lexical_cancellations.begin(Some(id));
        let caller = std::thread::current().id();
        let mut prepared_on = None;
        let mut events = Vec::new();
        let result = request.scope(|| {
            engine.run_search_stream_with_counts(
                shalom(&engine),
                |_| {
                    prepared_on = Some(std::thread::current().id());
                    if cancel {
                        engine.cancel_lexical_search(id);
                        // The worker sees the request's cancellation.
                        assert!(crate::lexical_cancellation::check_current().is_err());
                    }
                    Ok(HighlightPlan::none())
                },
                field,
                20,
                0,
                &ResultsOrder::Catalogue,
                &HighlightConfig::default(),
                50,
                false,
                None,
                &request,
                &mut |update| {
                    events.push(update);
                    true
                },
            )
        });
        (result, prepared_on.unwrap() != caller, events)
    };
    let (cold, beside, cold_events) = run(1, false);
    cold.unwrap();
    assert!(beside);
    let (warm, beside, warm_events) = run(2, false);
    warm.unwrap();
    assert!(!beside, "a cached page has no index pass to overlap");
    let shape = |events: &[SearchStreamUpdate]| {
        events
            .iter()
            .map(|e| {
                (
                    e.total_count,
                    e.book_counts.clone(),
                    e.results
                        .iter()
                        .map(|r| (r.id, r.text.clone()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shape(&cold_events), shape(&warm_events));
    assert_eq!(cold_events[0].total_count, Some(34));
    assert!(cold_events[0].results.is_empty());
    assert_eq!(
        cold_events
            .iter()
            .map(|e| e.results.len())
            .collect::<Vec<_>>(),
        [0, 10, 10]
    );

    engine.page_cache.clear();
    let (cancelled, _, events) = run(3, true);
    assert!(LexicalSearchCancelled::is(&cancelled.unwrap_err()));
    assert!(events.iter().all(|e| e.results.is_empty()));
}

/// Entries that tie on `(sort_val, id)`, as two books' lines with the same id do,
/// yield the same group in every arrival order.
#[test]
fn tied_group_entries_resolve_by_address_in_any_arrival_order() {
    let entry = |segment, doc, sort_val, id| (sort_val, id, DocAddress::new(segment, doc), id);
    let entries = [
        entry(1, 5, 7, 3),
        entry(0, 9, 7, 3),
        entry(2, 1, 7, 3),
        entry(0, 2, 7, 4),
        entry(1, 0, 6, 9),
        entry(0, 4, 7, 3),
    ];
    let collect = |order: &[usize]| {
        let mut groups = BoundedGroups::new();
        for &i in order {
            groups.add_entry((1, 42), entries[i]);
            // Another group whose best ties with this one's.
            groups.add_entry((1, entries[i].2.doc_id as u64 + 100), entry(3, 0, 6, 9));
        }
        let page = SearchEngine::finalize_grouped(
            GroupedHits {
                raw_total: 0,
                groups: groups.groups,
                truncated: false,
            },
            u32::MAX,
            0,
        );
        page.reps
            .into_iter()
            .map(|rep| (rep.address, rep.count, rep.siblings))
            .collect::<Vec<_>>()
    };
    let expected = collect(&[0, 1, 2, 3, 4, 5]);
    assert_eq!(expected[0].0, DocAddress::new(1, 0));
    let group = expected.iter().find(|rep| rep.1 == 6).unwrap();
    assert_eq!(
        group.2,
        [(0, 4), (0, 9), (1, 5), (2, 1), (0, 2)]
            .map(|(s, d)| DocAddress::new(s, d))
            .to_vec()
    );
    for order in [[5, 4, 3, 2, 1, 0], [2, 0, 5, 1, 4, 3], [3, 5, 1, 4, 0, 2]] {
        assert_eq!(collect(&order), expected);
    }
}

#[test]
fn identical_text_groups_of_tied_lines_are_the_same_on_every_run() {
    let _sources = crate::line_source::TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    // The same ids and long texts in four unordered books, over several segments.
    for book in 0..4 {
        for id in 0..30u64 {
            let text = format!(
                "שלום אמר רבי עקיבא כל ישראל יש להם חלק {}",
                ["א", "ב", "ג"][id as usize % 3]
            );
            engine
                .add_document_at(
                    id,
                    "ספר",
                    "סימן",
                    "/root",
                    &text,
                    0,
                    false,
                    &format!("book{book}.txt"),
                    None,
                    None,
                    None,
                )
                .unwrap();
        }
        engine.commit().unwrap();
    }
    let query = shalom(&engine);
    let run = |engine: &SearchEngine| {
        engine.release_memory();
        let searcher = engine.index_reader.searcher();
        engine
            .collect_grouped(
                &searcher,
                &*query,
                &ResultGrouping::IdenticalText,
                100,
                0,
                &ResultsOrder::Catalogue,
            )
            .unwrap()
            .reps
            .into_iter()
            .map(|rep| (rep.address, rep.count, rep.siblings))
            .collect::<Vec<_>>()
    };
    let first = run(&engine);
    assert_eq!(first.len(), 3);
    for _ in 0..20 {
        assert_eq!(run(&engine), first);
    }
}

#[test]
fn empty_flat_stream_pages_neither_prepare_highlights_nor_wait_for_them() {
    let (engine, _dir) = fixture();
    let field = engine.schema.get_field("text").unwrap();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    for (limit, offset, no_hits) in [(0, 0, false), (10, 10_000, false), (10, 0, true)] {
        engine.page_cache.clear();
        let request = engine.lexical_cancellations.begin(None);
        let query: Box<dyn Query> = if no_hits {
            Box::new(EmptyQuery)
        } else {
            Box::new(AllQuery)
        };
        let mut updates = Vec::new();
        let started = std::time::Instant::now();
        engine
            .run_search_stream_with_counts(
                query,
                |_| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    Ok(HighlightPlan::none())
                },
                field,
                limit,
                offset,
                &ResultsOrder::Catalogue,
                &HighlightConfig::default(),
                50,
                false,
                None,
                &request,
                &mut |update| {
                    updates.push(update);
                    true
                },
            )
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_millis(400));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].total_count, Some(if no_hits { 0 } else { 34 }));
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn a_failed_pass_returns_its_own_error_without_preparing_highlights() {
    let (engine, _dir) = fixture();
    let field = engine.schema.get_field("text").unwrap();
    engine.cancel_lexical_search(21);
    let request = engine.lexical_cancellations.begin(Some(21));
    let mut events = 0;
    let result = request.finish(engine.run_search_stream_with_counts(
        Box::new(AllQuery),
        |_| panic!("a failed pass must not prepare highlights"),
        field,
        10,
        0,
        &ResultsOrder::Catalogue,
        &HighlightConfig::default(),
        50,
        false,
        None,
        &request,
        &mut |_| {
            events += 1;
            true
        },
    ));
    assert!(LexicalSearchCancelled::is(&result.unwrap_err()));
    assert_eq!(events, 0);
}

#[test]
fn a_closed_sink_does_not_surface_a_panicking_preparation() {
    let (engine, _dir) = fixture();
    let field = engine.schema.get_field("text").unwrap();
    let request = engine.lexical_cancellations.begin(None);
    let result = engine.run_search_stream_with_counts(
        Box::new(AllQuery),
        |_| panic!("prepared badly"),
        field,
        10,
        0,
        &ResultsOrder::Catalogue,
        &HighlightConfig::default(),
        50,
        false,
        None,
        &request,
        &mut |_| false,
    );
    assert!(result.is_ok());
}

fn traces_of(traces: &[serde_json::Value], id: u32) -> Vec<&serde_json::Value> {
    traces
        .iter()
        .filter(|trace| trace["request_id"] == id)
        .collect()
}

fn stream_events(engine: &SearchEngine, id: u32) -> usize {
    let mut events = 0;
    engine
        .exact_stream_into(
            "שלום".into(),
            20,
            0,
            ResultsOrder::Catalogue,
            None,
            50,
            Some(id),
            &mut |_| {
                events += 1;
                true
            },
        )
        .unwrap();
    events
}

fn highlight(engine: &SearchEngine, id: u32) -> Option<HighlightPattern> {
    engine
        .generate_index_highlight_pattern(
            "שלום".into(),
            0,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            None,
            Some(id),
            None,
        )
        .unwrap()
}

#[test]
fn the_calls_of_one_traced_request_share_its_id_and_time_their_stages() {
    let (engine, _dir) = fixture();
    crate::request_trace::testing::with_tracing(true, || {
        assert_eq!(stream_events(&engine, 31), 3);
        let count = engine.count_exact("שלום".into(), vec![], false, false, Some(31), None, None);
        assert_eq!(count.unwrap(), 34);
        assert!(highlight(&engine, 31).is_some());
        assert!(highlight(&engine, 31).is_some());
        assert_eq!(stream_events(&engine, 32), 3);

        let all = crate::request_trace::testing::traces();
        let traces = traces_of(&all, 31);
        assert_eq!(traces.len(), 4, "{traces:?}");
        assert!(traces.iter().all(|trace| trace["outcome"] == "completed"
            && trace["cancel_to_end_us"].is_null()
            && trace["api"].as_str().unwrap().contains("search_engine.rs")));
        let stream = traces[0];
        for stage in ["plan", "collect", "highlight_prep", "hydrate", "emit"] {
            assert!(stream["stages"][stage]["us"].is_u64(), "{stage}: {stream}");
        }
        assert_eq!(stream["stages"]["emit"]["calls"], 3);
        assert!(stream["first_emit_us"].is_u64());
        assert_eq!(
            stream["caches"]["page"],
            serde_json::json!({"hits": 0, "misses": 1})
        );
        // The count is the one the stream's pass stored.
        assert!(traces[1]["stages"]["count"]["us"].is_u64());
        assert_eq!(
            traces[1]["caches"]["total"],
            serde_json::json!({"hits": 1, "misses": 0})
        );
        assert!(traces[2]["stages"]["highlight_pattern"]["us"].is_u64());
        assert_eq!(traces[2]["caches"]["highlight_pattern"]["misses"], 1);
        assert!(traces[2]["caches"]["terms"]["misses"].as_u64().unwrap() > 0);
        // The pattern cache holds its matcher weakly, so a repeat once the first is dropped
        // computes again, its term sets usually from the cache.
        assert_eq!(traces[3]["caches"]["highlight_pattern"]["misses"], 1);
        assert!(traces[3]["caches"]["terms"].is_object());

        let again = traces_of(&all, 32);
        assert_eq!(again.len(), 1);
        assert_eq!(
            again[0]["caches"]["page"],
            serde_json::json!({"hits": 1, "misses": 0})
        );
        assert!(again[0]["stages"].get("hydrate").is_some());
    });
}

#[test]
fn an_untraced_engine_records_nothing_and_its_probes_allocate_nothing() {
    let (engine, _dir) = fixture();
    crate::request_trace::testing::with_tracing(false, || {
        assert_eq!(stream_events(&engine, 33), 3);
        let ((), bytes) = crate::allocation_counter::allocated(|| {
            let request = engine.lexical_cancellations.begin(None);
            request
                .scope(|| {
                    let flag = crate::lexical_cancellation::LexicalFlag::current();
                    let _entered = flag.enter();
                    let _stage = crate::request_trace::stage(crate::request_trace::Stage::Collect);
                    crate::request_trace::cache(crate::request_trace::Cache::Page, true);
                    flag.note_cache(crate::request_trace::Cache::Terms, false);
                    Ok(())
                })
                .unwrap();
        });
        assert_eq!(bytes, 0);
        assert!(crate::request_trace::testing::traces().is_empty());
    });
}

#[test]
fn a_cancelled_stream_records_how_long_it_ran_after_the_cancel() {
    let (engine, _dir) = fixture();
    crate::request_trace::testing::with_tracing(true, || {
        let result = engine.exact_stream_into(
            "שלום".into(),
            100,
            0,
            ResultsOrder::Catalogue,
            None,
            50,
            Some(35),
            &mut |_| {
                engine.cancel_lexical_search(35);
                std::thread::sleep(std::time::Duration::from_millis(2));
                true
            },
        );
        assert!(LexicalSearchCancelled::is(&result.err().unwrap()));
        let traces = crate::request_trace::testing::traces();
        let traces = traces_of(&traces, 35);
        assert_eq!(traces.len(), 1);
        let trace = traces[0];
        assert_eq!(trace["outcome"], "cancelled");
        let drain = trace["cancel_to_end_us"].as_u64().unwrap();
        assert!(drain >= 2_000 && drain <= trace["total_us"].as_u64().unwrap());
        assert!(trace["stages"].get("hydrate").is_none(), "{trace}");

        // A request cancelled before it starts stops at once.
        engine.cancel_lexical_search(36);
        assert!(exact(&engine, 0, None, Some(36)).is_err());
        let traces = crate::request_trace::testing::traces();
        let early = traces_of(&traces, 36)[0];
        assert_eq!(early["outcome"], "cancelled");
        assert!(early["cancel_to_end_us"].as_u64().unwrap() <= early["total_us"].as_u64().unwrap());
    });
}

#[test]
fn highlight_pattern_counters_count_computations_and_cache_hits() {
    let (engine, _dir) = fixture();
    let stats = || engine.highlight_pattern_stats();
    assert_eq!(stats()["started"], 0);
    assert!(highlight(&engine, 1).is_some());
    assert!(highlight(&engine, 2).is_some());
    engine.cancel_lexical_search(3);
    assert!(engine
        .generate_index_highlight_pattern(
            "עולם".into(),
            0,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            None,
            Some(3),
            None,
        )
        .is_err());
    let stats = stats();
    let counts = ["started", "completed", "from_cache", "cancelled"].map(|name| &stats[name]);
    // A repeat computes again (the cache holds the matcher weakly); a request cancelled
    // before it starts computes nothing.
    assert_eq!(
        counts,
        [2, 2, 0, 0].map(serde_json::Value::from).each_ref(),
        "{stats}"
    );
    assert_eq!(stats["cache_entries"], 1);
    assert!(stats["cache_bytes"].as_u64().unwrap() > 0);
    let json = crate::api::diagnostics::engine_highlight_pattern_stats(&engine);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json).unwrap(),
        stats
    );
}
