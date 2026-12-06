//! Opt-in, real-corpus measurements. All writes go to OTZARIA_PERF_INDEX and OTZARIA_PERF_OUT.

use super::*;
use crate::api::library_indexing::{
    IndexingCancellationToken, LibraryBookInput, LibraryBookSource,
};
use std::fs::OpenOptions;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

struct Config {
    database: PathBuf,
    index: PathBuf,
    output: PathBuf,
    mode: String,
    samples: usize,
}

impl Config {
    fn record_indexing(&self) {
        let metrics = crate::indexing_diagnostics::snapshot();
        self.record(serde_json::json!({"kind":"indexing_diagnostics",
            "buffered_bytes":metrics.buffered_bytes,"peak_buffered_bytes":metrics.peak_buffered_bytes,
            "spilled_bytes":metrics.spilled_bytes,"source_lock_wait_micros":metrics.source_lock_wait_micros,
            "source_lock_hold_micros":metrics.source_lock_hold_micros,"source_read_micros":metrics.source_read_micros,
            "prepare_micros":metrics.prepare_micros}));
    }
    fn read() -> Self {
        let path = |name| PathBuf::from(std::env::var_os(name).expect(name));
        Self {
            database: path("OTZARIA_PERF_DB"),
            index: path("OTZARIA_PERF_INDEX"),
            output: path("OTZARIA_PERF_OUT"),
            mode: std::env::var("OTZARIA_PERF_MODE").unwrap_or_else(|_| "search".into()),
            samples: std::env::var("OTZARIA_PERF_SAMPLES")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(100),
        }
    }

    fn record(&self, value: serde_json::Value) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.output)
            .unwrap();
        serde_json::to_writer(&mut file, &value).unwrap();
        writeln!(file).unwrap();
    }

    fn engine(&self) -> SearchEngine {
        std::fs::create_dir_all(&self.index).unwrap();
        configure_line_source(self.database.display().to_string()).unwrap();
        let mut engine = SearchEngine::new(self.index.to_str().unwrap());
        let dictionary = self.database.with_file_name("lexical.db");
        if dictionary.is_file() {
            assert!(engine.set_magic_dictionary_path(dictionary.display().to_string()));
        }
        engine.warm_book_order().unwrap();
        let searcher = engine.index_reader.searcher();
        self.record(self.manifest(&engine, &searcher, &dictionary));
        self.record(serde_json::json!({
            "kind": "setup", "index": self.index, "docs": searcher.num_docs(),
            "snapshot": format!("{:016x}", page_cache::snapshot_of(&searcher)),
            "segments": searcher.segment_readers().iter().map(|reader| serde_json::json!({
                "id": reader.segment_id().uuid_string(), "max_doc": reader.max_doc(),
                "deleted": reader.num_deleted_docs(), "delete_opstamp": reader.delete_opstamp(),
            })).collect::<Vec<_>>(),
        }));
        engine
    }

    fn manifest(
        &self,
        engine: &SearchEngine,
        searcher: &Searcher,
        dictionary: &Path,
    ) -> serde_json::Value {
        use crate::perf_manifest::{file_identity, index_identity, manifest, Hashing};
        let env = |name: &str| std::env::var(name).ok();
        manifest(
            "corpus_performance",
            index_identity(&self.index),
            serde_json::json!({
                // No hashing: reading the databases first would warm what the run measures.
                "library_db": file_identity(&self.database, Hashing::Metadata),
                "lexical_db": dictionary.is_file().then(|| file_identity(dictionary, Hashing::Metadata)),
            }),
            serde_json::json!({
                "documents": searcher.num_docs(),
                "snapshot": format!("{:016x}", page_cache::snapshot_of(searcher)),
                "schema": check_index_compatibility_path(&self.index).found_schema_version,
                "book_order_revision": engine.book_order_revision(),
                "magic_dictionary": engine.has_magic_dictionary(),
                "search_executor_threads": search_executor_threads(),
                "rayon_threads": rayon::current_num_threads(),
                "writer_heap_size": engine.writer_heap_size,
            }),
            serde_json::json!({
                "mode": self.mode, "samples": self.samples,
                "full_library": env("OTZARIA_PERF_FULL").is_some(),
                "economy": env("OTZARIA_PERF_ECONOMY").is_some(),
                "strategy": env("OTZARIA_PERF_STRATEGY"),
                "stream": {"limit": STREAM_LIMIT, "chunk_size": STREAM_CHUNK, "match_nikud": false,
                           "match_taamim": false, "facets": [], "cancel_request_id": null},
                "cases": cases().iter().map(|c| serde_json::json!({
                    "query": c.query, "relevance": c.relevance, "grouping": c.group, "offset": c.offset,
                })).collect::<Vec<_>>(),
                "advanced_cases": advanced_cases().into_iter().map(AdvancedCase::to_json).collect::<Vec<_>>(),
            }),
        )
    }

    fn books(&self, stress: bool) -> Vec<LibraryBookInput> {
        let connection = rusqlite::Connection::open_with_flags(
            &self.database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let sql = if stress {
            "SELECT id,title FROM book WHERE id IN (SELECT id FROM book WHERE totalLines > 0 ORDER BY totalLines DESC LIMIT 4) ORDER BY id"
        } else if std::env::var_os("OTZARIA_PERF_FULL").is_some() {
            "SELECT id,title FROM book WHERE totalLines > 0 ORDER BY id"
        } else {
            "SELECT id,title FROM book WHERE totalLines > 0 AND \
             ((id % 37 = 0 AND totalLines <= 20000) OR id IN (SELECT id FROM book WHERE totalLines > 0 ORDER BY totalLines DESC LIMIT 5)) ORDER BY id"
        };
        let books = connection
            .prepare(sql)
            .unwrap()
            .query_map([], |row| {
                let id = row.get::<_, i64>(0)?;
                let title = row.get::<_, String>(1)?;
                Ok(LibraryBookInput {
                    source: LibraryBookSource::Library,
                    attached_slug: None,
                    book_id: id,
                    db_title: Some(title.clone()),
                    title,
                    topics: format!("/benchmark/{id}"),
                    file_path: format!("id:{id}"),
                    extra_facets: None,
                    source_hash: None,
                    text_storage: TextStorage::LibraryDb,
                })
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        books
    }
}

const STREAM_LIMIT: u32 = 100;
const STREAM_CHUNK: u32 = 50;

#[derive(Clone, Copy)]
struct Case {
    query: &'static str,
    relevance: bool,
    group: u8,
    offset: u32,
}

fn stream_sample(engine: &SearchEngine, case: Case) -> serde_json::Value {
    let started = Instant::now();
    let mut first_ms = None;
    let mut counts_ms = None;
    let mut first_size = 0;
    let mut results = Vec::new();
    let mut total = None;
    let mut groups = None;
    let mut book_counts = None;
    let mut truncated = false;
    engine
        .exact_stream_into(
            case.query.into(),
            STREAM_LIMIT,
            case.offset,
            if case.relevance {
                ResultsOrder::Relevance
            } else {
                ResultsOrder::Catalogue
            },
            match case.group {
                1 => Some(ResultGrouping::SameSection),
                2 => Some(ResultGrouping::IdenticalText),
                _ => None,
            },
            STREAM_CHUNK,
            None,
            &mut |update| {
                if !update.results.is_empty() && first_ms.is_none() {
                    first_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                    first_size = update.results.len();
                }
                if update.total_count.is_some() {
                    total = update.total_count;
                    counts_ms.get_or_insert(started.elapsed().as_secs_f64() * 1000.0);
                }
                if update.group_count.is_some() {
                    groups = update.group_count;
                }
                if update.book_counts.is_some() {
                    book_counts = update.book_counts;
                }
                truncated |= update.truncated;
                results.extend(update.results);
                true
            },
        )
        .unwrap();
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert!(results.len() <= STREAM_LIMIT as usize);
    if let (Some(total), Some(counts)) = (total, &book_counts) {
        assert_eq!(
            total as u64,
            counts.values().map(|n| u64::from(*n)).sum::<u64>()
        );
    }
    let mut digest = DefaultHasher::new();
    let mut identity_digest = DefaultHasher::new();
    let mut text_digest = DefaultHasher::new();
    let mut highlight_digest = DefaultHasher::new();
    let highlight = HighlightConfig::default();
    for result in &results {
        (
            result.id,
            &result.file_path,
            result.segment,
            &result.text,
            result.merged_count,
        )
            .hash(&mut digest);
        (
            result.id,
            &result.file_path,
            result.segment,
            result.merged_count,
        )
            .hash(&mut identity_digest);
        result.text.hash(&mut text_digest);
        let spans: Vec<_> = result
            .text
            .split(highlight.highlight_prefix.as_str())
            .skip(1)
            .filter_map(|tail| {
                tail.split_once(highlight.highlight_postfix.as_str())
                    .map(|(span, _)| span)
            })
            .collect();
        spans.hash(&mut highlight_digest);
        for sibling in &result.merged {
            (sibling.id, &sibling.file_path).hash(&mut digest);
            (sibling.id, &sibling.file_path, sibling.segment).hash(&mut identity_digest);
        }
    }
    let dump = std::env::var_os("OTZARIA_PERF_DUMP_RESULTS").map(|_| {
        results.iter().map(|result| serde_json::json!({
            "id": result.id, "file_path": result.file_path, "segment": result.segment,
            "title": result.title, "reference": result.reference, "text": result.text,
            "text_status": format!("{:?}", result.text_status),
            "continues_to_next_line": result.continues_to_next_line,
            "merged_count": result.merged_count,
            "merged": result.merged.iter().map(|sibling| serde_json::json!({
                "id": sibling.id, "file_path": sibling.file_path, "segment": sibling.segment,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>()
    });
    serde_json::json!({
        "kind": "stream", "query": case.query, "order": if case.relevance { "relevance" } else { "catalogue" },
        "grouping": case.group, "offset": case.offset, "limit": STREAM_LIMIT, "chunk_size": STREAM_CHUNK,
        "counts_ms": counts_ms, "first_ms": first_ms, "first_size": first_size, "total_ms": total_ms,
        "total": total, "groups": groups, "hits": results.len(), "truncated": truncated,
        "digest": format!("{:016x}",digest.finish()),
        "identity_digest": format!("{:016x}",identity_digest.finish()),
        "text_digest": format!("{:016x}",text_digest.finish()),
        "highlight_digest": format!("{:016x}",highlight_digest.finish()), "results": dump,
    })
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for query in ["שבת", "אמר", "תורה", "קריאת שמע", "פיקוח נפש", "רמבם"]
    {
        for relevance in [false, true] {
            cases.push(Case {
                query,
                relevance,
                group: 0,
                offset: 0,
            });
        }
    }
    for group in [1, 2] {
        for offset in [0, 100] {
            cases.push(Case {
                query: "שבת",
                relevance: false,
                group,
                offset,
            });
        }
    }
    cases
}

/// Segment count and deletes of what `searcher` sees (issue #106 · 25).
fn segment_health(searcher: &Searcher, index: &Path) -> serde_json::Value {
    let readers = searcher.segment_readers();
    let max_doc: u64 = readers.iter().map(|r| u64::from(r.max_doc())).sum();
    let deleted: u64 = readers
        .iter()
        .map(|r| u64::from(r.num_deleted_docs()))
        .sum();
    let worst = readers
        .iter()
        .map(|r| f64::from(r.num_deleted_docs()) / f64::from(r.max_doc().max(1)))
        .fold(0.0, f64::max);
    serde_json::json!({
        "segments": readers.len(), "max_doc": max_doc, "deleted": deleted,
        "live": searcher.num_docs(),
        "deletion_ratio": if max_doc == 0 { 0.0 } else { deleted as f64 / max_doc as f64 },
        "max_segment_deletion_ratio": worst,
        "bytes": crate::perf_manifest::index_identity(index)["bytes"],
    })
}

/// SameSection, SameParagraph, proximity and option-expanded words (issue #106 · 25).
#[derive(Clone, Copy)]
struct AdvancedCase {
    query: &'static str,
    distance: u32,
    scope: &'static str,
    options: &'static [&'static str],
}

impl AdvancedCase {
    fn to_json(self) -> serde_json::Value {
        serde_json::json!({"query": self.query, "distance": self.distance, "scope": self.scope,
            "options": self.options, "limit": STREAM_LIMIT, "order": "catalogue"})
    }

    fn search_scope(&self) -> SearchScope {
        match self.scope {
            "SameParagraph" => SearchScope::SameParagraph,
            "SameSection" => SearchScope::SameSection,
            _ => SearchScope::WordDistance,
        }
    }

    fn options(&self) -> HashMap<String, HashMap<String, bool>> {
        self.query
            .split_whitespace()
            .enumerate()
            .map(|(i, word)| {
                let enabled = self.options.iter().map(|o| (o.to_string(), true));
                (format!("{word}_{i}"), enabled.collect())
            })
            .collect()
    }
}

fn advanced_cases() -> Vec<AdvancedCase> {
    let case = |query, distance, scope, options| AdvancedCase {
        query,
        distance,
        scope,
        options,
    };
    vec![
        case("קריאת שמע", 0, "WordDistance", &[]),
        case("פיקוח נפש", 3, "WordDistance", &[]),
        case("שבת קודש", 0, "SameParagraph", &[]),
        case("שבת עירוב", 0, "SameSection", &[]),
        case("תורה", 0, "WordDistance", &["חלק ממילה"]),
        case(
            "קידוש השם",
            0,
            "WordDistance",
            &[hebrew_query::OPT_TYPO, "חלק ממילה"],
        ),
    ]
}

fn advanced_sample(engine: &SearchEngine, case: AdvancedCase, cold: bool) -> serde_json::Value {
    if cold {
        engine.release_memory();
    }
    let started = Instant::now();
    let results = engine
        .search_advanced(
            case.query.into(),
            String::new(),
            vec![],
            STREAM_LIMIT,
            0,
            case.distance,
            0,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            case.options(),
            HashMap::new(),
            ResultsOrder::Catalogue,
            false,
            false,
            case.search_scope(),
            SearchScope::WordDistance,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let page_ms = started.elapsed().as_secs_f64() * 1000.0;
    let count = engine
        .count_advanced_with_status(
            case.query.into(),
            String::new(),
            vec![],
            case.distance,
            0,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            case.options(),
            HashMap::new(),
            false,
            false,
            case.search_scope(),
            SearchScope::WordDistance,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let mut digest = DefaultHasher::new();
    for result in &results {
        (result.id, &result.file_path, result.segment, &result.text).hash(&mut digest);
    }
    let mut record = case.to_json();
    record.as_object_mut().unwrap().extend(
        serde_json::json!({"kind": "advanced", "cold": cold, "page_ms": page_ms,
            "total_ms": started.elapsed().as_secs_f64() * 1000.0, "hits": results.len(),
            "total": count.count, "truncated": count.truncated,
            "digest": format!("{:016x}", digest.finish())})
        .as_object()
        .unwrap()
        .clone(),
    );
    record
}

/// Re-adds every `step`-th book (shifted per round) in each of `rounds` commits, then
/// optimizes; segment health and query-cold samples after each step. Results must not change.
fn fragment(
    engine: &mut SearchEngine,
    books: &[LibraryBookInput],
    index: &Path,
    rounds: usize,
    step: usize,
    samples: usize,
    record: &mut dyn FnMut(serde_json::Value),
) {
    let mut expected = None;
    let mut measure = |engine: &SearchEngine,
                       round: serde_json::Value,
                       record: &mut dyn FnMut(serde_json::Value)| {
        let mut health = segment_health(&engine.index_reader.searcher(), index);
        health["kind"] = "segment_health".into();
        health["round"] = round.clone();
        record(health);
        let mut fingerprints = Vec::new();
        for case in cases().into_iter().filter(|case| case.group == 0) {
            for n in 0..samples {
                engine.release_memory();
                let mut sample = stream_sample(engine, case);
                sample["round"] = round.clone();
                sample["cold"] = true.into();
                if n == 0 {
                    fingerprints.push(serde_json::json!([
                        sample["total"],
                        sample["identity_digest"],
                        sample["text_digest"]
                    ]));
                }
                record(sample);
            }
        }
        match &expected {
            Some(expected) => assert_eq!(expected, &fingerprints, "round {round}"),
            None => expected = Some(fingerprints),
        }
    };
    measure(engine, "clean".into(), record);
    engine.open_index_writer().unwrap();
    for round in 1..=rounds {
        let chosen: Vec<_> = books
            .iter()
            .enumerate()
            .filter(|(i, _)| (i + round) % step == 0)
            .map(|(_, book)| book.clone())
            .collect();
        let started = Instant::now();
        engine
            .delete_documents_by_file_paths(
                chosen.iter().map(|book| book.file_path.clone()).collect(),
            )
            .unwrap();
        let results = engine
            .add_library_books(chosen, &IndexingCancellationToken::new())
            .unwrap();
        assert!(results.iter().all(|result| result.error.is_none()));
        let added_ms = started.elapsed().as_secs_f64() * 1000.0;
        engine.commit().unwrap();
        record(serde_json::json!({"kind": "fragment_round", "round": round,
            "books": results.len(), "add_ms": added_ms,
            "total_ms": started.elapsed().as_secs_f64() * 1000.0}));
        measure(engine, round.into(), record);
    }
    let started = Instant::now();
    engine.optimize().unwrap();
    record(serde_json::json!({"kind": "optimize",
        "total_ms": started.elapsed().as_secs_f64() * 1000.0}));
    measure(engine, "optimized".into(), record);
}

fn strategy_sample(
    engine: &SearchEngine,
    case: Case,
    split: bool,
    fuzzy: bool,
) -> serde_json::Value {
    // Cold for every cache that can hold a search's result or plan.
    engine.page_cache.clear();
    engine.plan_cache.clear();
    engine.grouped_cache.clear();
    let started = Instant::now();
    let searcher = engine.index_reader.searcher();
    let voc = SearchText::new(false, false);
    let text_f = engine.search_text_field(&voc).unwrap();
    let (query, plan) = if fuzzy {
        let tokens = engine.index_token_texts(case.query).unwrap();
        let phrases = engine.quoted_phrase_token_groups(case.query).unwrap();
        let query = engine
            .build_fuzzy_search_query(
                &tokens,
                &phrases,
                &[],
                1,
                case.relevance,
                text_f,
                &std::sync::Arc::default(),
            )
            .unwrap();
        let plan = engine
            .fuzzy_highlight_plan(&searcher, &tokens, &phrases, 1, text_f)
            .unwrap();
        (query, plan)
    } else {
        let (query, _) = engine
            .build_exact_query(case.query, &[], &voc, &std::sync::Arc::default())
            .unwrap();
        let plan = engine
            .exact_highlight_plan(&searcher, case.query, &voc)
            .unwrap();
        (query, plan)
    };
    let page = engine
        .ranked_page(
            &searcher,
            query.as_ref(),
            100,
            0,
            &if case.relevance {
                ResultsOrder::Relevance
            } else {
                ResultsOrder::Catalogue
            },
            if split {
                PageCounts::None
            } else {
                PageCounts::TotalAndBooks
            },
        )
        .unwrap();
    let hl = HighlightConfig::default();
    let field = engine.search_text_field(&voc).unwrap();
    let generator = SearchEngine::make_snippet_generator(
        &searcher,
        plan.query.as_deref().unwrap_or(query.as_ref()),
        field,
        &hl,
    )
    .unwrap();
    let first_len = page.addresses.len().min(10);
    let mut results = SearchEngine::build_results_with_generator(
        &engine.schema,
        &searcher,
        &generator,
        field,
        page.addresses[..first_len].to_vec(),
        &hl,
        plan.phrase.as_ref(),
    )
    .unwrap();
    let first_ms = started.elapsed().as_secs_f64() * 1000.0;
    let counts = if split {
        searcher
            .search(query.as_ref(), &BookCountCollector)
            .unwrap()
    } else {
        page.book_counts.unwrap()
    };
    results.extend(
        SearchEngine::build_results_with_generator(
            &engine.schema,
            &searcher,
            &generator,
            field,
            page.addresses[first_len..].to_vec(),
            &hl,
            plan.phrase.as_ref(),
        )
        .unwrap(),
    );
    let mut digest = DefaultHasher::new();
    for result in &results {
        (result.id, &result.file_path, result.segment, &result.text).hash(&mut digest);
    }
    serde_json::json!({"kind":"strategy", "query":case.query, "relevance":case.relevance,
        "split":split,"fuzzy":fuzzy,"first_ms":first_ms,"total_ms":started.elapsed().as_secs_f64()*1000.0,
        "total":counts.values().map(|n|u64::from(*n)).sum::<u64>(), "digest":format!("{:016x}",digest.finish())})
}

#[test]
#[ignore = "needs OTZARIA_PERF_DB/INDEX/OUT; run alone in release"]
fn measure_corpus() {
    let config = Config::read();
    match config.mode.as_str() {
        "build" => {
            assert!(
                !config.index.join("meta.json").exists(),
                "benchmark build needs a new index"
            );
            let mut engine = config.engine();
            let books = config.books(false);
            let order: Vec<_> = books
                .iter()
                .enumerate()
                .map(|(i, book)| BookOrderEntry {
                    file_path: book.file_path.clone(),
                    catalogue_order: i as u32,
                    generation_order: i as u32,
                })
                .collect();
            engine.set_book_order(order).unwrap();
            engine.set_bulk_indexing(true).unwrap();
            engine.open_index_writer().unwrap();
            let started = Instant::now();
            let results = engine
                .add_library_books(books, &IndexingCancellationToken::new())
                .unwrap();
            for result in &results {
                assert!(result.error.is_none(), "{:?}", result);
            }
            let added_ms = started.elapsed().as_secs_f64() * 1000.0;
            engine.commit().unwrap();
            engine.set_bulk_indexing(false).unwrap();
            engine.optimize().unwrap();
            config.record(serde_json::json!({ "kind":"build", "books":results.len(),
                "docs":engine.get_document_count(), "add_ms":added_ms,
                "total_ms":started.elapsed().as_secs_f64()*1000.0, "segments":engine.get_segment_count().unwrap(),
                "process": crate::perf_manifest::process_usage().to_json() }));
            config.record_indexing();
        }
        "search" => {
            let engine = config.engine();
            for case in cases() {
                config.record(stream_sample(&engine, case));
                for _ in 1..config.samples {
                    config.record(stream_sample(&engine, case));
                }
            }
        }
        "strategy" => {
            let engine = config.engine();
            for fuzzy in [false, true] {
                for case in cases().into_iter().filter(|case| case.group == 0) {
                    for n in 0..config.samples {
                        for split in if n % 2 == 0 {
                            [false, true]
                        } else {
                            [true, false]
                        } {
                            let chosen = std::env::var("OTZARIA_PERF_STRATEGY").unwrap_or_default();
                            if chosen == "split" && !split || chosen == "combined" && split {
                                continue;
                            }
                            config.record(strategy_sample(&engine, case, split, fuzzy));
                        }
                    }
                }
            }
        }
        "index" | "mixed" => {
            let mut engine = config.engine();
            if std::env::var_os("OTZARIA_PERF_ECONOMY").is_some() {
                engine.set_economy_indexing(true).unwrap();
            }
            engine.set_bulk_indexing(true).unwrap();
            engine.open_index_writer().unwrap();
            let books = config.books(true);
            let started = Instant::now();
            std::thread::scope(|scope| {
                let shared = &engine;
                let indexing = scope.spawn(move || {
                    shared
                        .add_library_books(books, &IndexingCancellationToken::new())
                        .unwrap()
                });
                if config.mode == "mixed" {
                    let all_cases = cases();
                    let mut n = 0;
                    while !indexing.is_finished() {
                        config.record(stream_sample(shared, all_cases[n % 4]));
                        n += 1;
                    }
                }
                let results = indexing.join().unwrap();
                for result in &results {
                    assert!(result.error.is_none(), "{:?}", result);
                }
                config.record(serde_json::json!({ "kind":"index", "books":results.len(),
                    "docs":results.iter().map(|r|u64::from(r.docs)).sum::<u64>(),
                    "total_ms":started.elapsed().as_secs_f64()*1000.0,
                    "process": crate::perf_manifest::process_usage().to_json() }));
            });
            engine.rollback().unwrap();
            config.record_indexing();
        }
        "advanced" => {
            let engine = config.engine();
            let cold = std::env::var_os("OTZARIA_PERF_COLD").is_some();
            for case in advanced_cases() {
                for _ in 0..config.samples {
                    config.record(advanced_sample(&engine, case, cold));
                }
            }
        }
        // Updates OTZARIA_PERF_FRAGMENT_PERCENT (10) of the books of a "build" index in each
        // of OTZARIA_PERF_FRAGMENT_ROUNDS (3) commits, then optimizes.
        "fragment" => {
            let mut engine = config.engine();
            let books = config.books(false);
            let number = |name: &str, default: usize| {
                std::env::var(name)
                    .ok()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(default)
            };
            let percent = number("OTZARIA_PERF_FRAGMENT_PERCENT", 10).clamp(1, 100);
            fragment(
                &mut engine,
                &books,
                &config.index,
                number("OTZARIA_PERF_FRAGMENT_ROUNDS", 3),
                (100 / percent).max(1),
                config.samples,
                &mut |record| config.record(record),
            );
        }
        mode => panic!("unknown benchmark mode {mode}"),
    }
}

#[test]
#[ignore = "generated SQLite fixtures; run alone in release"]
fn measure_preparation_modes() {
    let _guard = crate::external_text_tests::guard();
    let root = tempfile::tempdir().unwrap();
    for (name, book_count, lines, order) in [
        (
            "medium",
            4usize,
            12_000usize,
            vec![false, true, true, false, false, true],
        ),
        ("large", 1, 80_000, vec![true, false, false, true]),
    ] {
        let path = root.path().join(format!("{name}.db"));
        let inputs =
            crate::library_indexing_tests::preparation_budget_fixture(&path, book_count, lines);
        let mut expected = None;
        for (run, economy) in order.into_iter().enumerate() {
            let index = root.path().join(format!("{name}-{run}"));
            std::fs::create_dir(&index).unwrap();
            configure_line_source(path.to_str().unwrap().into()).unwrap();
            let mut engine = SearchEngine::new(index.to_str().unwrap());
            engine.set_bulk_indexing(true).unwrap();
            engine.set_economy_indexing(economy).unwrap();
            crate::indexing_diagnostics::reset();
            let started = Instant::now();
            let results = engine
                .add_library_books(inputs.clone(), &IndexingCancellationToken::new())
                .unwrap();
            let add_ms = started.elapsed().as_secs_f64() * 1000.0;
            engine.commit().unwrap();
            let total_ms = started.elapsed().as_secs_f64() * 1000.0;
            let metrics = crate::indexing_diagnostics::snapshot();
            if name == "medium" && !economy {
                assert_eq!(metrics.spilled_bytes, 0);
            }
            assert!(results
                .iter()
                .all(|result| result.status
                    == crate::api::library_indexing::LibraryBookStatus::Indexed));
            assert_eq!(engine.get_document_count(), (book_count * lines) as u64);
            let stamps: Vec<_> = results
                .iter()
                .map(|result| {
                    (
                        result.docs,
                        result.content_hash,
                        result.text_hash,
                        result.metadata_hash,
                    )
                })
                .collect();
            let search = stream_sample(
                &engine,
                Case {
                    query: "שורה",
                    relevance: false,
                    group: 0,
                    offset: 0,
                },
            );
            let parity = (stamps, search["digest"].clone(), search["total"].clone());
            if let Some(expected) = &expected {
                assert_eq!(&parity, expected);
            } else {
                expected = Some(parity);
            }
            println!(
                "{}",
                serde_json::json!({"fixture":name,"economy":economy,"run":run,"books":book_count,"docs":book_count*lines,"add_ms":add_ms,"total_ms":total_ms,"spilled_bytes":metrics.spilled_bytes,"peak_buffered_bytes":metrics.peak_buffered_bytes,"search_digest":search["digest"]})
            );
        }
    }
}

#[test]
fn fragment_and_advanced_modes_run_on_a_small_library() {
    let _guard = crate::external_text_tests::guard();
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("source.db");
    let books = crate::library_indexing_tests::preparation_budget_fixture(&database, 4, 300);
    let index = root.path().join("index");
    std::fs::create_dir(&index).unwrap();
    configure_line_source(database.to_str().unwrap().into()).unwrap();
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    engine.open_index_writer().unwrap();
    engine
        .add_library_books(books.clone(), &IndexingCancellationToken::new())
        .unwrap();
    engine.commit().unwrap();
    let mut records = Vec::new();
    fragment(&mut engine, &books, &index, 2, 2, 1, &mut |r| {
        records.push(r)
    });
    let health: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "segment_health")
        .collect();
    assert_eq!(health.len(), 4);
    assert_eq!(health[0]["deleted"], 0);
    assert!(health[1]["deleted"].as_u64().unwrap() > 0);
    assert_eq!(health[3]["deleted"], 0, "optimize reclaims the deletes");
    assert!(health.iter().all(|h| h["live"] == 1200));
    let partial = AdvancedCase {
        query: "מקור",
        ..advanced_cases()[4]
    };
    let sample = advanced_sample(&engine, partial, true);
    // 4 books of 300 lines, 4 of them a heading or a short line.
    assert_eq!(sample["total"], 1184, "{sample}");
    for case in advanced_cases() {
        assert!(advanced_sample(&engine, case, false)["total"].is_u64());
    }
}
