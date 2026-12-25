//! חוזה חיפוש בעיצוב המקור: התאמות, מיקומים, ספירות, עימוד ותאימות אינדקס.

use super::*;
use crate::api::library_indexing::{LibraryBookSource, LibraryBookStatus};
use tempfile::TempDir;

const RAW: &str = "אור עולם רגיל\n<h1>אור עולם</h1>\n<b>אור עולם</b> פירוש\n<strong>אור</strong> טקסט <b>עולם</b>\n<b>אור</b> <b>עולם</b>\n<b>אור</b> עולם\n<span style='font-weight:700'>אור עולם</span>\n<b style='font-weight:normal'>אור עולם</b>\n<b>אוֹר עוֹלָם</b>\nאוֹר עוֹלָם\n<b>אורעולם</b>\n<b>או</b>רעולם";

fn engine() -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    (SearchEngine::new(dir.path().to_str().unwrap()), dir)
}

fn add_book(engine: &mut SearchEngine, path: &str, raw: &str) {
    engine
        .add_text_book(
            path.into(),
            format!("/bold/{path}"),
            path.into(),
            raw.into(),
            None,
            TextStorage::InIndex,
            None,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
}

fn exact(
    engine: &SearchEngine,
    query: &str,
    limit: u32,
    offset: u32,
    bold: Option<bool>,
) -> SearchPageResult {
    engine
        .search_and_count_exact(
            query.into(),
            vec![],
            limit,
            offset,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            None,
            bold,
            None,
        )
        .unwrap()
}

fn advanced(
    engine: &SearchEngine,
    query: &str,
    negative: &str,
    distance: u32,
    scope: SearchScope,
) -> SearchPageResult {
    engine
        .search_and_count_advanced(
            query.into(),
            negative.into(),
            vec![],
            100,
            0,
            distance,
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
            SearchScope::SameParagraph,
            None,
            None,
            None,
            None,
            None,
            Some(true),
            None,
        )
        .unwrap()
}

#[test]
fn schema_12_appends_source_fields_without_changing_existing_fields() {
    assert_eq!(INDEX_SCHEMA_VERSION, 12);
    let old = schema_of_version(11).unwrap();
    let new = current_schema();
    for (field, entry) in old.fields() {
        assert_eq!(new.get_field_entry(field), entry);
    }
    assert_eq!(new.fields().count(), old.fields().count() + 4);
    for name in [bold_text::TEXT_FIELD, bold_text::VOCALIZED_FIELD] {
        let entry = new.get_field_entry(new.get_field(name).unwrap());
        assert!(entry.is_indexed() && !entry.is_stored() && !entry.is_fast());
    }
    let spans = new.get_field_entry(new.get_field(bold_text::SPANS_FIELD).unwrap());
    assert!(spans.is_stored() && !spans.is_indexed() && !spans.is_fast());
    assert_eq!(LINE_TEXT_VERSION, 4);
}

#[test]
fn source_headings_and_bold_words_preserve_real_phrase_distances() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", RAW);
    assert!(engine.supports_bold_text_search());
    let page = exact(&engine, "אור עולם", 100, 0, Some(true));
    assert_eq!(page.total_count, 5);
    assert_eq!(
        page.results.iter().map(|r| r.segment).collect::<Vec<_>>(),
        [1, 2, 4, 6, 8]
    );
    assert!(!page.truncated);
    assert_eq!(exact(&engine, "אור עולם", 100, 0, None).total_count, 9);
    assert_eq!(
        exact(&engine, "אור עולם", 100, 0, Some(false)).total_count,
        9
    );
    assert_eq!(exact(&engine, "אורעולם", 100, 0, Some(true)).total_count, 1);
    assert_eq!(
        advanced(&engine, "אור עולם", "", 0, SearchScope::WordDistance).total_count,
        5
    );
    assert_eq!(
        advanced(&engine, "אור עולם", "", 1, SearchScope::WordDistance).total_count,
        6
    );
}

#[test]
fn omitted_paragraph_end_tags_do_not_disable_bold_search() {
    let (mut engine, _dir) = engine();
    let mut raw = "<p><b>ישן\n<p>רגיל\n".to_string();
    for _ in 0..300 {
        raw.push_str("<p>רגיל\n");
    }
    raw.push_str("<p><b>אור עולם</b>");
    add_book(&mut engine, "paragraphs", &raw);
    let page = exact(&engine, "אור עולם", 10, 0, Some(true));
    assert_eq!(page.total_count, 1);
    assert_eq!(page.results[0].segment, 302);
    assert!(page.results[0].text.contains("<font"));
    assert_eq!(exact(&engine, "רגיל", 10, 0, Some(true)).total_count, 0);
}

#[test]
fn omitted_table_end_tags_keep_bold_search_scoped_to_each_cell() {
    let (mut engine, _dir) = engine();
    let mut raw = "<table><tr><td style='font-weight:bold'>מודגש<td>רגיל\n".to_string();
    for _ in 0..300 {
        raw.push_str("<tr><td>רגיל<td>רגיל\n");
    }
    raw.push_str("<tr><td><b>אור עולם</b></table>");
    add_book(&mut engine, "table", &raw);
    assert_eq!(exact(&engine, "מודגש", 10, 0, Some(true)).total_count, 1);
    assert_eq!(exact(&engine, "רגיל", 10, 0, Some(true)).total_count, 0);
    assert_eq!(exact(&engine, "אור עולם", 10, 0, Some(true)).total_count, 1);
}

#[test]
fn counts_facets_and_pages_filter_before_collecting() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", RAW);
    add_book(&mut engine, "b", "אור עולם\n<b>אור עולם</b>\nאור עולם");
    let full = exact(&engine, "אור עולם", 100, 0, Some(true));
    assert_eq!(full.total_count, 6);
    let mut ids = Vec::new();
    for offset in 0..6 {
        let page = exact(&engine, "אור עולם", 1, offset, Some(true));
        assert_eq!(page.total_count, 6);
        assert_eq!(page.results.len(), 1);
        ids.push(page.results[0].id);
    }
    assert_eq!(ids, full.results.iter().map(|r| r.id).collect::<Vec<_>>());
    assert!(exact(&engine, "אור עולם", 1, 6, Some(true))
        .results
        .is_empty());
    let count_only = exact(&engine, "אור עולם", 0, 0, Some(true));
    assert_eq!(count_only.total_count, 6);
    assert!(count_only.results.is_empty());
    assert_eq!(
        engine
            .count_exact(
                "אור עולם".into(),
                vec![],
                false,
                false,
                None,
                Some(true),
                None
            )
            .unwrap(),
        6
    );
    assert_eq!(
        engine
            .count_by_book_exact(
                "אור עולם".into(),
                vec![],
                false,
                false,
                None,
                Some(true),
                None
            )
            .unwrap(),
        HashMap::from([("a".into(), 5), ("b".into(), 1)])
    );
    let facets = engine
        .get_facet_counts_exact(
            "אור עולם".into(),
            vec![],
            "/bold".into(),
            false,
            false,
            Some(true),
            None,
        )
        .unwrap();
    let counts: HashMap<_, _> = facets.into_iter().map(|f| (f.path, f.count)).collect();
    assert_eq!(
        counts,
        HashMap::from([("/bold/a".into(), 5), ("/bold/b".into(), 1)])
    );
    let filtered = engine
        .search_and_count_exact(
            "אור עולם".into(),
            vec!["/bold/b".into()],
            1,
            0,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            None,
            Some(true),
            None,
        )
        .unwrap();
    assert_eq!((filtered.total_count, filtered.results[0].segment), (1, 1));
}

#[test]
fn scoped_expansion_budget_and_bold_filter_keep_independent_cache_entries() {
    const QUERY: &str = "לא נתכונו אצלי אותן הדברים שכתבת";
    let (mut engine, _dir) = engine();
    add_book(
        &mut engine,
        "selected",
        &format!(
            "<b>{QUERY}</b>\n<b>תתתלא נתכוונו אצלי אותן הדברים שכתבת</b>\nתתשלא נתכוונו אצלי אותן הדברים שכתבת"
        ),
    );

    // The same 9,000 external prefixes as #5903 also occur in the bold field.
    // A selected-book query must retain its rare form without admitting the
    // unbold occurrence, even after either field has populated the term cache.
    // The unbold-only prefix also requires the cache key to distinguish fields.
    let letters: Vec<char> = "אבגדהוזחטיכלמנסעפצקרשת".chars().collect();
    let n = letters.len();
    let outside = (0..9_000)
        .map(|i| {
            format!(
                "{}{}{}לא",
                letters[i / (n * n)],
                letters[(i / n) % n],
                letters[i % n]
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    add_book(
        &mut engine,
        "outside",
        &format!("<b>{outside}</b>\n<b>{QUERY}</b>"),
    );

    let page = |facets: Vec<String>, bold, limit, offset, any_order| {
        let options = QUERY
            .split_whitespace()
            .enumerate()
            .map(|(i, word)| {
                (
                    format!("{word}_{i}"),
                    HashMap::from([("קידומות".into(), true), ("כתיב מלא/חסר".into(), true)]),
                )
            })
            .collect();
        engine
            .search_and_count_advanced(
                QUERY.into(),
                String::new(),
                facets,
                limit,
                offset,
                7,
                7,
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                options,
                HashMap::new(),
                ResultsOrder::Catalogue,
                false,
                false,
                SearchScope::WordDistance,
                SearchScope::WordDistance,
                None,
                None,
                None,
                Some(any_order),
                None,
                bold,
                None,
            )
            .unwrap()
    };
    let selected = || vec!["/bold/selected".to_string()];
    for any_order in [false, true] {
        for bold in [Some(true), None, Some(false), Some(true)] {
            let result = page(selected(), bold, 100, 0, any_order);
            let expected = if bold == Some(true) {
                vec![0, 1]
            } else {
                vec![0, 1, 2]
            };
            assert_eq!(result.total_count as usize, expected.len());
            assert_eq!(
                result.results.iter().map(|r| r.segment).collect::<Vec<_>>(),
                expected
            );
            assert!(!result.truncated);
        }
        for offset in 0..2 {
            let result = page(selected(), Some(true), 1, offset, any_order);
            assert_eq!(result.total_count, 2);
            assert_eq!(result.results.len(), 1);
            assert_eq!(result.results[0].segment, u64::from(offset));
            assert!(!result.truncated);
        }
    }
    let canonical = page(
        vec!["/bold/selected".into(), "/bold/selected".into()],
        Some(true),
        0,
        0,
        false,
    );
    assert_eq!(canonical.total_count, 2);
    assert!(canonical.results.is_empty());
    assert!(!canonical.truncated);
    let unrestricted = page(vec![], Some(true), 100, 0, false);
    assert_eq!(unrestricted.total_count, 2);
    assert!(
        unrestricted.truncated,
        "the global budget still applies to bold terms"
    );
}

#[test]
fn grouping_does_not_reintroduce_unbold_occurrences() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", RAW);
    for grouping in [ResultGrouping::SameSection, ResultGrouping::IdenticalText] {
        let page = engine
            .search_and_count_exact(
                "אור עולם".into(),
                vec![],
                100,
                0,
                ResultsOrder::Catalogue,
                false,
                false,
                Some(grouping),
                None,
                Some(true),
                None,
            )
            .unwrap();
        assert_eq!(page.total_count, 5);
        assert_eq!(page.group_count, Some(page.results.len() as u32));
        assert_eq!(page.results.iter().map(|r| r.merged_count).sum::<u32>(), 5);
        for result in page.results {
            assert!([1, 2, 4, 6, 8].contains(&result.segment));
            assert!(result
                .merged
                .iter()
                .all(|item| [1, 2, 4, 6, 8].contains(&item.segment)));
        }
    }
}

#[test]
fn advanced_negative_and_fuzzy_queries_share_the_same_source_scope() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", RAW);
    // "פירוש" רגיל בשורה מודגשת אינו מפעיל שלילה המוגבלת לטקסט מודגש.
    assert_eq!(
        advanced(&engine, "אור עולם", "פירוש", 1, SearchScope::WordDistance).total_count,
        6
    );
    add_book(&mut engine, "b", "<b>אור עולם פירוש</b>");
    assert_eq!(
        advanced(&engine, "אור עולם", "", 1, SearchScope::WordDistance).total_count,
        7
    );
    assert_eq!(
        advanced(&engine, "אור עולם", "פירוש", 1, SearchScope::WordDistance).total_count,
        6
    );
    let fuzzy = engine
        .search_and_count_fuzzy(
            "אור עולם".into(),
            vec![],
            100,
            0,
            0,
            ResultsOrder::Catalogue,
            false,
            false,
            None,
            None,
            Some(true),
            None,
        )
        .unwrap();
    assert_eq!(fuzzy.total_count, 7);
    assert_eq!(
        engine
            .count_fuzzy(
                "אור עולם".into(),
                vec![],
                0,
                false,
                false,
                None,
                Some(true),
                None
            )
            .unwrap(),
        7
    );
    let section = advanced(&engine, "אור עולם", "", 0, SearchScope::SameSection);
    assert!(section.total_count > 0);
    assert!(section
        .results
        .iter()
        .all(|r| r.file_path == "b" || [1, 2, 3, 4, 5, 6, 8].contains(&r.segment)));
}

#[test]
fn vocalization_remains_independent_of_bold_scope() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", RAW);
    let count = |nikud, taamim, bold| {
        engine
            .count_exact("אוֹר".into(), vec![], nikud, taamim, None, bold, None)
            .unwrap()
    };
    assert_eq!(count(true, false, Some(true)), 1);
    assert_eq!(count(true, false, None), 2);
    assert_eq!(count(false, false, Some(true)), 7);
    assert_eq!(count(false, false, None), 10);
    let page = engine
        .search_and_count_fuzzy(
            "אוֹר".into(),
            vec![],
            100,
            0,
            0,
            ResultsOrder::Catalogue,
            true,
            false,
            None,
            None,
            Some(true),
            None,
        )
        .unwrap();
    assert_eq!(page.total_count, 1);
    assert!(
        page.results[0].text.contains("<font color=red>אוֹר</font>"),
        "{}",
        page.results[0].text
    );
}

#[test]
fn repeated_unbold_words_never_steal_the_snippet_highlight() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", "אור רגיל <b>אור עולם</b> אור");
    let single = exact(&engine, "אור", 10, 0, Some(true));
    assert_eq!(
        single.results[0].text,
        "אור רגיל <font color=red>אור</font> עולם אור"
    );
    let phrase = exact(&engine, "אור עולם", 10, 0, Some(true));
    assert_eq!(
        phrase.results[0].text,
        "אור רגיל <font color=red>אור</font> <font color=red>עולם</font> אור"
    );
}

#[test]
fn cross_line_phrases_require_bold_edges_and_render_the_matching_seam() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", "<b>אור</b>\n<strong>עולם</strong>\n<h1>הפרדה</h1>\nאור\n<b>עולם</b>\n<h1>הפרדה</h1>\n<b>אור</b>\nעולם\n<h1>הפרדה</h1>\nאור עולם רגיל <b>אור</b>\n<b>עולם</b>\n<h1>הפרדה</h1>\n<b>אור</b> טקסט\n<b>עולם</b>");
    let page = exact(&engine, "אור עולם", 100, 0, Some(true));
    assert_eq!(page.total_count, 2);
    assert_eq!(
        page.results.iter().map(|r| r.segment).collect::<Vec<_>>(),
        [0, 9]
    );
    assert!(page
        .results
        .iter()
        .all(|r| r.continues_to_next_line && r.text.contains("<br>")));
    let repeated = &page.results[1].text;
    assert!(repeated.starts_with("אור עולם רגיל "), "{repeated}");
    assert_eq!(repeated.matches("<font color=red>אור</font>").count(), 1);
    assert_eq!(repeated.matches("<font color=red>עולם</font>").count(), 1);
}

#[test]
fn every_ingestion_path_and_spill_preserves_filtered_token_positions() {
    let raw = "אור רגיל <b>אוֹר</b> טקסט <strong>עוֹלָם</strong>";
    for mode in 0..7 {
        let (mut engine, _dir) = engine();
        engine.open_index_writer().unwrap();
        let book = TextBookMeta {
            title: "a".into(),
            topics: "/bold/a".into(),
            file_path: "a".into(),
            extra_facets: vec![],
            source_hash: 0,
        };
        match mode {
            0 => add_book(&mut engine, "a", raw),
            1 => {
                engine.set_economy_indexing(true).unwrap();
                add_book(&mut engine, "a", raw);
            }
            2 => {
                engine
                    .add_text_book_bytes(
                        "a".into(),
                        "/bold/a".into(),
                        "a".into(),
                        raw.as_bytes().to_vec(),
                        None,
                        TextStorage::InIndex,
                        None,
                        None,
                    )
                    .unwrap();
            }
            3 => {
                engine
                    .add_document(0, "a", "", "/bold/a", raw, 0, false, "a", None, None)
                    .unwrap();
            }
            4 => {
                engine
                    .add_documents_batch(vec![SearchEngine::single_input(
                        0, "a", "", "/bold/a", raw, 0, false, "a", None, None,
                    )])
                    .unwrap();
            }
            _ => {
                let policy = PreparationPolicy {
                    document_bytes: 1,
                    ..engine.library_preparation_policy()
                };
                let mut prepared = if mode == 5 {
                    engine
                        .prepare_text_book_fast(
                            &book,
                            raw,
                            TextStorage::InIndex,
                            &[],
                            policy,
                            &|| false,
                        )
                        .unwrap()
                } else {
                    let mut text = crate::indexing_buffers::TextBuffer::new(1);
                    text.push_str(raw).unwrap();
                    let mut stored = crate::indexing_buffers::OrdinalBuffer::default();
                    engine
                        .prepare_text_book_buffer(
                            &book,
                            &mut text,
                            TextStorage::InIndex,
                            &mut stored,
                            policy,
                            &|| false,
                        )
                        .unwrap()
                };
                assert!(prepared.spooled_documents.is_some());
                prepared
                    .enqueue(engine.index_writer.read().as_ref().unwrap())
                    .unwrap();
            }
        }
        engine.commit().unwrap();
        assert_eq!(
            exact(&engine, "אור", 20, 0, Some(true)).total_count,
            1,
            "path {mode}"
        );
        assert_eq!(
            exact(&engine, "אור עולם", 20, 0, Some(true)).total_count,
            0,
            "path {mode}"
        );
        assert_eq!(
            advanced(&engine, "אור עולם", "", 1, SearchScope::WordDistance).total_count,
            1,
            "path {mode}"
        );
        assert_eq!(
            engine
                .count_exact("אוֹר".into(), vec![], true, false, None, Some(true), None)
                .unwrap(),
            1,
            "path {mode}"
        );
    }
}

#[test]
fn multiline_source_styles_survive_streaming_windows_and_do_not_leak_to_other_books() {
    let raw = "<b>אור\nעולם</b>\nאור עולם\n<b>אור<span style='font-weight:normal'>\nעולם</span></b>\n<h2>כותרת\nנמשכת</h2>";
    for mode in 0..3 {
        let (mut engine, _dir) = engine();
        if mode == 0 {
            add_book(&mut engine, "a", raw);
        } else if mode == 1 {
            engine.set_economy_indexing(true).unwrap();
            add_book(&mut engine, "a", raw);
        } else {
            engine.open_index_writer().unwrap();
            let book = TextBookMeta {
                title: "a".into(),
                topics: "/bold/a".into(),
                file_path: "a".into(),
                extra_facets: vec![],
                source_hash: 0,
            };
            let policy = PreparationPolicy {
                window_lines: 1,
                document_bytes: 1,
                ..engine.library_preparation_policy()
            };
            let mut text = crate::indexing_buffers::TextBuffer::new(1);
            text.push_str(raw).unwrap();
            let mut stored = crate::indexing_buffers::OrdinalBuffer::default();
            let mut prepared = engine
                .prepare_text_book_buffer(
                    &book,
                    &mut text,
                    TextStorage::InIndex,
                    &mut stored,
                    policy,
                    &|| false,
                )
                .unwrap();
            assert!(prepared.spooled_documents.is_some());
            prepared
                .enqueue(engine.index_writer.read().as_ref().unwrap())
                .unwrap();
            engine.commit().unwrap();
        }
        let phrase = exact(&engine, "אור עולם", 20, 0, Some(true));
        assert_eq!(phrase.total_count, 1, "mode {mode}");
        assert_eq!(phrase.results[0].segment, 0);
        assert!(phrase.results[0].continues_to_next_line);
        assert_eq!(exact(&engine, "אור", 20, 0, Some(true)).total_count, 2);
        assert_eq!(exact(&engine, "עולם", 20, 0, Some(true)).total_count, 1);
        assert_eq!(exact(&engine, "נמשכת", 20, 0, Some(true)).total_count, 1);
        add_book(&mut engine, "b", "<b>סוף פתוח");
        add_book(&mut engine, "c", "אור עולם");
        assert_eq!(exact(&engine, "אור עולם", 20, 0, Some(true)).total_count, 1);
    }
}

#[test]
fn library_database_indexing_preserves_bold_scope_and_validates_display_text() {
    let _guard = crate::external_text_tests::guard();
    let db_dir = TempDir::new().unwrap();
    let path = db_dir.path().join("bold.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE book(id INTEGER PRIMARY KEY, title TEXT);
        INSERT INTO book VALUES(1, 'בדיקה');
        CREATE TABLE line(id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, content TEXT);
        CREATE INDEX lines_by_book ON line(bookId, lineIndex);
        CREATE TABLE line_note(lineId INTEGER, noteIndex INTEGER, charPos INTEGER, hasMarker INTEGER, body TEXT);").unwrap();
    for (index, line) in ["אור רגיל <b>אור עולם</b>", "אור עולם", "<h2>אור עולם</h2>"]
        .into_iter()
        .enumerate()
    {
        db.execute(
            "INSERT INTO line VALUES(?1,1,?2,?3)",
            rusqlite::params![index + 1, index, line],
        )
        .unwrap();
    }
    configure_line_source(path.to_string_lossy().into_owned()).unwrap();
    let (mut engine, _dir) = engine();
    engine.open_index_writer().unwrap();
    let indexed = engine
        .add_library_books(
            vec![LibraryBookInput {
                source: LibraryBookSource::Library,
                attached_slug: None,
                book_id: 1,
                db_title: Some("בדיקה".into()),
                title: "בדיקה".into(),
                topics: "/bold".into(),
                file_path: "id:1".into(),
                extra_facets: None,
                source_hash: None,
                text_storage: TextStorage::LibraryDb,
            }],
            &IndexingCancellationToken::new(),
        )
        .unwrap();
    engine.commit().unwrap();
    assert_eq!(indexed[0].status, LibraryBookStatus::Indexed);
    assert_eq!(indexed[0].text_storage, TextStorage::LibraryDb);
    let results = exact(&engine, "אור עולם", 100, 0, Some(true));
    assert_eq!(results.total_count, 2);
    assert_eq!(
        results
            .results
            .iter()
            .map(|r| r.segment)
            .collect::<Vec<_>>(),
        [0, 2]
    );
    assert!(results
        .results
        .iter()
        .all(|r| r.text_status == TextStatus::Ok));
    assert!(results.results[0]
        .text
        .starts_with("אור רגיל <font color=red>אור</font>"));
    let cancel = UserRegexCancellationToken::new();
    assert_eq!(
        engine
            .count_user_regex(r"/אור\b.*עולם/".into(), vec![], &cancel, Some(true), None)
            .unwrap()
            .count,
        2
    );
    assert_eq!(exact(&engine, "אור עולם", 100, 0, None).total_count, 3);
    db.execute("UPDATE line SET content='טקסט אחר לחלוטין' WHERE id=1", [])
        .unwrap();
    let stale = exact(&engine, "אור עולם", 100, 0, Some(true));
    assert_eq!(stale.total_count, 2);
    assert_eq!(stale.results[0].text_status, TextStatus::Stale);
    assert!(!stale.results[0].text.contains("<font"));
}

#[test]
fn schemas_10_and_11_remain_usable_without_partial_upgrade() {
    for version in [10, 11] {
        let dir = TempDir::new().unwrap();
        let old = schema_of_version(version).unwrap();
        Index::create_in_dir(dir.path(), old.clone()).unwrap();
        write_index_metadata(
            dir.path(),
            &index_metadata(version, Some(ChunkKeyRecipe::current())),
        )
        .unwrap();
        let metadata = fs::read(index_metadata_path(dir.path())).unwrap();
        let marker = dir.path().join("unrelated-user-file");
        fs::write(&marker, "keep").unwrap();
        {
            let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
            assert!(!engine.supports_bold_text_search());
            add_book(&mut engine, "a", "<h1>אור עולם</h1>\n<b>אור עולם</b>");
            assert_eq!(exact(&engine, "אור עולם", 100, 0, None).total_count, 2);
            let error = engine
                .count_exact("אור".into(), vec![], false, false, None, Some(true), None)
                .unwrap_err();
            assert!(error
                .to_string()
                .contains("bold_text_search_requires_rebuild"));
            for regex in ["/אור/", r"/אור\b.*עולם/"] {
                let error = engine
                    .count_user_regex(
                        regex.into(),
                        vec![],
                        &UserRegexCancellationToken::new(),
                        Some(true),
                        None,
                    )
                    .err()
                    .expect("older schema must reject source-bold regex search");
                assert!(error
                    .to_string()
                    .contains("bold_text_search_requires_rebuild"));
            }
        }
        assert_eq!(fs::read(index_metadata_path(dir.path())).unwrap(), metadata);
        assert_eq!(Index::open_in_dir(dir.path()).unwrap().schema(), old);
        assert_eq!(fs::read_to_string(marker).unwrap(), "keep");
        let reopened = SearchEngine::open_read_only(dir.path().to_str().unwrap()).unwrap();
        assert!(!reopened.supports_bold_text_search());
        assert_eq!(exact(&reopened, "אור", 100, 0, Some(false)).total_count, 2);
    }
}

#[test]
fn regex_counts_ranges_and_cached_pages_keep_the_source_scope() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", "אור עולם\n😀 אור רגיל <b>אור עולם</b>\n<b>אור</b> טקסט <b>עולם</b>\n<b>אור</b> <b>עולם</b>");
    let cancel = UserRegexCancellationToken::new();
    let count = |regex: &str, bold| {
        engine
            .count_user_regex(regex.into(), vec![], &cancel, bold, None)
            .unwrap()
            .count
    };
    // An inner boundary selects the existing cross-space regex contract. A plain
    // `אור.*עולם` is intentionally a single-word pattern, even without bold scope.
    assert_eq!(count(r"/אור\b.*עולם/", None), 4);
    assert_eq!(count(r"/אור\b.*עולם/", Some(true)), 2);
    assert_eq!(count("/אור\\s+עולם/", Some(true)), 2);
    assert_eq!(count("/אור/", Some(true)), 3);
    assert_eq!(count("/^אור/", Some(true)), 2);
    assert_eq!(count(r"/אור\b.*עולם/", None), 4);
    let mut updates = Vec::new();
    engine
        .user_regex_stream_into(
            "/אור\\s+עולם$/",
            &[],
            1,
            0,
            &ResultsOrder::Catalogue,
            1,
            &cancel.flag,
            &mut |update| {
                updates.push(update);
                true
            },
            true,
            &std::sync::Arc::default(),
        )
        .unwrap();
    let row = updates
        .iter()
        .find(|update| !update.results.is_empty())
        .unwrap();
    assert_eq!(row.results[0].segment, 1);
    assert_eq!(row.match_ranges[0].ranges.len(), 1);
    let plain = "😀 אור רגיל אור עולם";
    let start = plain[..plain.rfind("אור").unwrap()].encode_utf16().count() as u32;
    assert_eq!(row.match_ranges[0].ranges[0].start, start);
    assert_eq!(updates.last().unwrap().total_count, Some(2));
    assert!(
        row.results[0]
            .text
            .contains("רגיל <font color=red>אור עולם</font>"),
        "{}",
        row.results[0].text
    );
}

#[test]
fn index_highlight_terms_and_cache_use_the_request_field() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", "שלים\n<b>שלום</b>");
    let normal = engine
        .generate_index_fuzzy_highlight_pattern("שלום".into(), 1, None, None)
        .unwrap()
        .unwrap()
        .matcher
        .unwrap();
    let bold = engine
        .generate_index_fuzzy_highlight_pattern("שלום".into(), 1, None, Some(true))
        .unwrap()
        .unwrap()
        .matcher
        .unwrap();
    assert_eq!(normal.find_matches("שלים".into(), vec![]).len(), 1);
    assert!(bold.find_matches("שלים".into(), vec![]).is_empty());
    assert_eq!(
        bold.find_matches_in_bold("שלום <b>שלום</b>".into(), vec![], None,)
            .len(),
        1
    );
    let normal_again = engine
        .generate_index_fuzzy_highlight_pattern("שלום".into(), 1, None, Some(false))
        .unwrap()
        .unwrap()
        .matcher
        .unwrap();
    assert_eq!(normal_again.find_matches("שלים".into(), vec![]).len(), 1);
}

#[test]
fn reader_source_ranges_carry_multiline_styles_and_reject_invalid_metadata() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", "<b>אור\nעולם</b>\nרגיל");
    let matcher = engine
        .generate_index_fuzzy_highlight_pattern("עולם".into(), 0, None, Some(true))
        .unwrap()
        .unwrap()
        .matcher
        .unwrap();
    let ranges = || {
        source_bold_ranges_for_lines(vec!["<b>אור".into(), "עולם</b>".into(), "רגיל".into()])
            .remove(1)
    };
    assert_eq!(exact(&engine, "עולם", 10, 0, Some(true)).total_count, 1);
    assert!(matcher
        .find_matches_in_bold("עולם</b>".into(), vec![], None)
        .is_empty());
    assert_eq!(
        matcher
            .find_matches_in_bold("עולם</b>".into(), vec![], Some(ranges()))
            .len(),
        1
    );
    // Explicit supplied ranges are authoritative even after HTML was removed.
    assert_eq!(
        matcher
            .find_matches_in_bold("עולם".into(), vec![], Some(ranges()))
            .len(),
        1
    );
    assert!(matcher
        .find_matches_in_bold("<b>עולם</b>".into(), vec![], Some(vec![]))
        .is_empty());
    let regex = prepare_user_regex_matcher("/עולם$/".into()).unwrap();
    assert_eq!(
        regex
            .find_matches_in_bold("עולם</b>".into(), Some(ranges()))
            .len(),
        1
    );
    for invalid in [
        vec![HighlightRange { start: 0, end: 999 }],
        vec![
            HighlightRange { start: 2, end: 4 },
            HighlightRange { start: 0, end: 2 },
        ],
        vec![
            HighlightRange { start: 0, end: 4 },
            HighlightRange { start: 2, end: 4 },
        ],
        vec![HighlightRange { start: 1, end: 4 }],
    ] {
        assert!(matcher
            .find_matches_in_bold("😀עולם".into(), vec![], Some(invalid))
            .is_empty());
    }
}

#[test]
fn display_regex_retains_source_offsets_and_real_anchor_context() {
    let data = "😀 אור רגיל <b>אור עולם</b>";
    let matcher = prepare_user_regex_matcher(r"/אור\b.*עולם/".into()).unwrap();
    let found = matcher.find_matches_in_bold(data.into(), None);
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].start,
        "😀 אור רגיל <b>".encode_utf16().count() as u32
    );
    assert!(prepare_user_regex_matcher("/^אור/".into())
        .unwrap()
        .find_matches_in_bold(data.into(), None,)
        .is_empty());
    assert_eq!(
        prepare_user_regex_matcher("/אור.*עולם$/".into())
            .unwrap()
            .find_matches_in_bold(data.into(), None,)
            .len(),
        1
    );
    assert!(matcher
        .find_matches_in_bold("<b>אור</b> טקסט <b>עולם</b>".into(), None,)
        .is_empty());
    assert_eq!(
        matcher
            .find_matches_in_bold("<b>אור</b> <b>עולם</b>".into(), None,)
            .len(),
        1
    );
}

#[test]
fn parallel_requests_do_not_share_the_bold_option() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "a", RAW);
    std::thread::scope(|threads| {
        for (bold, expected) in [(Some(true), 5), (None, 9), (Some(false), 9)] {
            let engine = &engine;
            threads.spawn(move || {
                for _ in 0..8 {
                    assert_eq!(exact(engine, "אור עולם", 2, 1, bold).total_count, expected);
                }
            });
        }
    });
}
