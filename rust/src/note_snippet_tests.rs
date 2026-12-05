//! Synthetic regressions for Otzaria/otzaria#3292. These deliberately do not claim to
//! reproduce an unavailable corpus release; both HTML and line_note fixtures are here.

use super::*;
use crate::api::library_indexing::{
    IndexingCancellationToken, LibraryBookInput, LibraryBookSource, LibraryBookStatus,
};
use tempfile::TempDir;

const BOOK: &str = "/notes-fixture.txt";
const RAW: &str =
    "גוף<sup class=\"footnote-marker\">12</sup><i class=\"footnote\">מפורשת ניכרת</i> סוף";
const NOTE: &str = "<otzaria-note>";
const END_NOTE: &str = "</otzaria-note>";
const MARKER: &str = "<otzaria-note-marker>";

fn engine() -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    (SearchEngine::new(dir.path().to_str().unwrap()), dir)
}

fn add_book(engine: &mut SearchEngine, book: &str, raw: &str, storage: TextStorage) {
    assert_eq!(
        engine
            .add_text_book_placed(
                "ספר בדיקה".into(),
                "/notes".into(),
                book.into(),
                0,
                0,
                raw.into(),
                None,
                storage,
                None,
            )
            .unwrap() as usize,
        raw.split('\n').count()
    );
    engine.commit().unwrap();
}

fn exact(engine: &SearchEngine, query: &str) -> Vec<SearchResult> {
    engine
        .search_exact(
            query.into(),
            vec![],
            20,
            0,
            ResultsOrder::Relevance,
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap()
}

fn assert_note(hit: &SearchResult, word: &str) {
    assert_eq!(hit.text_status, TextStatus::Ok);
    assert!(
        hit.text.contains(NOTE),
        "note boundary absent: {}",
        hit.text
    );
    assert!(hit.text.contains(END_NOTE), "note not closed: {}", hit.text);
    let note = hit
        .text
        .split_once(NOTE)
        .unwrap()
        .1
        .split_once(END_NOTE)
        .unwrap()
        .0;
    assert!(note.contains(word), "word outside its note: {}", hit.text);
    assert!(
        note.contains("<font color=red>"),
        "note match lost its highlight: {}",
        hit.text
    );
}

#[test]
fn note_provenance_stored_book_keeps_marker_body_and_highlight_distinct() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, BOOK, RAW, TextStorage::InIndex);
    let hits = exact(&engine, "מפורשת");
    assert_eq!(hits.len(), 1);
    assert_note(&hits[0], "מפורשת");
    assert!(hits[0]
        .text
        .contains("<otzaria-note-marker>12</otzaria-note-marker>"));
    assert!(hits[0]
        .text
        .contains("<otzaria-note><font color=red>מפורשת</font> ניכרת</otzaria-note>"));
    let document = engine.get_document_by_id(hits[0].id).unwrap().unwrap();
    assert_eq!(document.text, "גוף 12 מפורשת ניכרת סוף");
    assert!(
        !document.text.contains("otzaria-note"),
        "raw document API stays unannotated"
    );
    // The smart lexical API was merged while this change was under review.
    // Its exact and fuzzy renderers must retain the same source boundaries.
    for (query, mode) in [
        ("מפורשת", SemanticLexicalMode::Exact),
        ("מפורשת", SemanticLexicalMode::Fuzzy),
        ("\"מפורשת ניכרת\"", SemanticLexicalMode::Exact),
        ("\"מפורשת ניכרת\"", SemanticLexicalMode::Fuzzy),
    ] {
        let smart_hits = engine
            .search_smart_lexical(
                query.into(),
                vec![],
                20,
                0,
                mode,
                0,
                ResultsOrder::Relevance,
                false,
                false,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(smart_hits.len(), 1, "smart query: {query}");
        assert_eq!(smart_hits[0].id, hits[0].id);
        assert_note(&smart_hits[0], "מפורשת");
        assert!(smart_hits[0]
            .text
            .contains("<otzaria-note-marker>12</otzaria-note-marker>"));
    }
    for mode in [SemanticLexicalMode::Exact, SemanticLexicalMode::Fuzzy] {
        let reversed_phrase = engine
            .search_smart_lexical(
                "\"ניכרת מפורשת\"".into(),
                vec![],
                20,
                0,
                mode,
                0,
                ResultsOrder::Relevance,
                false,
                false,
                None,
                None,
                None,
            )
            .unwrap();
        assert!(
            reversed_phrase.is_empty(),
            "a quoted phrase keeps its order"
        );
    }
}

#[test]
fn note_provenance_every_text_ingestion_path_preserves_the_same_snippet() {
    let mut outputs = Vec::new();
    for mode in 0..5 {
        let (mut engine, _dir) = engine();
        match mode {
            0 => add_book(&mut engine, BOOK, RAW, TextStorage::InIndex),
            1 => {
                engine.set_economy_indexing(true).unwrap();
                add_book(&mut engine, BOOK, RAW, TextStorage::InIndex);
            }
            2 => {
                engine
                    .add_text_book_bytes_placed(
                        "ספר בדיקה".into(),
                        "/notes".into(),
                        BOOK.into(),
                        0,
                        0,
                        RAW.as_bytes().to_vec(),
                        None,
                        TextStorage::InIndex,
                        None,
                    )
                    .unwrap();
                engine.commit().unwrap();
            }
            3 => {
                engine
                    .add_document(
                        0,
                        "ספר בדיקה",
                        "",
                        "/notes",
                        RAW,
                        0,
                        false,
                        BOOK,
                        None,
                        None,
                    )
                    .unwrap();
                engine.commit().unwrap();
            }
            _ => {
                let input = SearchEngine::single_input(
                    0,
                    "ספר בדיקה",
                    "",
                    "/notes",
                    RAW,
                    0,
                    false,
                    BOOK,
                    None,
                    None,
                );
                engine.add_documents_batch(vec![input]).unwrap();
                engine.commit().unwrap();
            }
        }
        let hits = exact(&engine, "מפורשת");
        assert_eq!(hits.len(), 1, "ingestion path {mode}");
        assert_note(&hits[0], "מפורשת");
        outputs.push(hits[0].text.clone());
    }
    assert!(
        outputs.windows(2).all(|pair| pair[0] == pair[1]),
        "{outputs:?}"
    );
}

#[test]
fn note_provenance_repeated_body_words_are_never_reclassified_as_notes() {
    let (mut engine, _dir) = engine();
    add_book(
        &mut engine,
        BOOK,
        "זהה <i class='footnote'>זהה</i> זהה <i class='footnote'>זהה</i>",
        TextStorage::InIndex,
    );
    let hits = exact(&engine, "זהה");
    assert_eq!(hits.len(), 1);
    let html = &hits[0].text;
    assert_eq!(html.matches(NOTE).count(), 2, "{html}");
    assert!(html.starts_with("<font color=red>זהה</font> "), "{html}");
    assert_eq!(
        html.matches("<otzaria-note><font color=red>זהה</font></otzaria-note>")
            .count(),
        2
    );
}

#[test]
fn note_provenance_a_cropped_late_match_keeps_its_actual_note_offset() {
    let (mut engine, _dir) = engine();
    let raw = format!(
        "{}<i class='footnote'>{} מופעיחיד {}</i> סוף",
        "מילים בגוף ".repeat(100),
        "בתוך ההערה ".repeat(80),
        "המשך הערה ".repeat(80)
    );
    add_book(&mut engine, BOOK, &raw, TextStorage::InIndex);
    let hits = exact(&engine, "מופעיחיד");
    assert_eq!(hits.len(), 1);
    assert_note(&hits[0], "מופעיחיד");
    assert!(
        hits[0].text.len() < raw.len() / 2,
        "fixture must really crop"
    );
    assert!(
        hits[0].text.starts_with(NOTE),
        "cropped content still begins inside the note: {}",
        hits[0].text
    );
    assert!(hits[0].text.ends_with(END_NOTE));
}

#[test]
fn note_provenance_vocalized_query_and_vocalized_display_keep_the_marks() {
    let (mut engine, _dir) = engine();
    let raw = "גוף <i class='footnote'>בָּרָא מִלָּה</i> סוף";
    add_book(&mut engine, BOOK, raw, TextStorage::InIndex);
    let matched = engine
        .search_exact(
            "בָּרָא".into(),
            vec![],
            10,
            0,
            ResultsOrder::Relevance,
            true,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(matched.len(), 1);
    assert_note(&matched[0], "בָּרָא");
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            set_vocalized_snippets(false);
        }
    }
    let _reset = Reset;
    set_vocalized_snippets(true);
    let shown = exact(&engine, "ברא");
    assert_eq!(shown.len(), 1);
    assert_note(&shown[0], "בָּרָא");
    assert!(shown[0]
        .text
        .contains("<otzaria-note><font color=red>בָּרָא</font> מִלָּה</otzaria-note>"));
}

#[test]
fn note_provenance_normalized_vocalized_inputs_borrow_only_matching_html() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            set_vocalized_snippets(false);
        }
    }
    let _reset = Reset;
    let raw = "גוף <i class='footnote'>בָּרָא מִלָּה footnote</i> סוף";
    let (plain, vocalized) = hebrew_query::normalize_line_for_indexing(raw);
    let vocalized = vocalized.unwrap();
    for mode in 0..3 {
        let (mut engine, _dir) = engine();
        if mode == 0 {
            engine
                .add_document(
                    0,
                    "ספר בדיקה",
                    "",
                    "/notes",
                    raw,
                    0,
                    false,
                    BOOK,
                    None,
                    None,
                )
                .unwrap();
        } else {
            let mut input = SearchEngine::single_input(
                0,
                "ספר בדיקה",
                "",
                "/notes",
                raw,
                0,
                false,
                BOOK,
                None,
                None,
            );
            if mode == 1 {
                input.text_vocalized = Some(vocalized.clone());
            } else {
                input.text = plain.clone();
            }
            engine.add_documents_batch(vec![input]).unwrap();
        }
        engine.commit().unwrap();
        let matched = engine
            .search_exact(
                "בָּרָא".into(),
                vec![],
                10,
                0,
                ResultsOrder::Relevance,
                true,
                false,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(matched.len(), 1, "ingestion path {mode}");
        assert_note(&matched[0], "בָּרָא");
        set_vocalized_snippets(false);
        let unvocalized = exact(&engine, "ברא");
        assert_eq!(unvocalized.len(), 1);
        assert_note(&unvocalized[0], "ברא");
        set_vocalized_snippets(true);
        let shown = exact(&engine, "ברא");
        assert_eq!(shown.len(), 1);
        assert_note(&shown[0], "בָּרָא");
    }

    let different = "גוף מִלָּה בָּרָא footnote סוף";
    let notes = NoteSpans::from_renderings(raw, different, &plain, Some(different));
    assert!(notes.display(different.into(), true).spans.is_empty());
}

#[test]
fn note_provenance_a_natural_ellipsis_at_the_cut_is_not_a_synthetic_one() {
    let raw = "<i class='footnote'>אב…גד</i>";
    let (plain, vocalized) = hebrew_query::normalize_line_for_indexing(raw);
    let text = NoteSpans::from_html(raw, &plain, vocalized.as_deref()).display(plain, false);
    assert_eq!(
        bounded_display_snippet(&text, "אב".len() as u32),
        "<otzaria-note>אב</otzaria-note>…"
    );
    assert_eq!(
        bounded_display_snippet(&text, "אב…".len() as u32),
        "<otzaria-note>אב…</otzaria-note>…"
    );
    assert_eq!(
        bounded_display_snippet(&text, text.len() as u32),
        "<otzaria-note>אב…גד</otzaria-note>"
    );
    assert_eq!(bounded_display_snippet(&text, 0), "…");
}

#[cfg(feature = "semantic-integration")]
#[test]
fn note_provenance_semantic_ellipsis_keeps_explicit_crop_boundaries() {
    let raw = "<i class='footnote'>…אב…גד…</i>";
    let (plain, vocalized) = hebrew_query::normalize_line_for_indexing(raw);
    let text = NoteSpans::from_html(raw, &plain, vocalized.as_deref()).display(plain, false);
    let (window, html) =
        crate::semantic_highlight::marked_snippet_at(&text, "…".len().."…אב".len(), "אב".len())
            .unwrap();
    assert_eq!(window, "…".len().."…אב".len());
    let html = crate::semantic_highlight::with_ellipsis(
        text.annotate(html, window.start, "<mark>", "</mark>"),
        window.start > 0,
        window.end < text.len(),
    );
    assert_eq!(html, "…<otzaria-note><mark>אב</mark></otzaria-note>…");
}

/// A line's edges are its body words: notes on two lines are not one phrase.
#[test]
fn note_provenance_notes_on_neighbouring_lines_are_not_joined() {
    let (mut engine, _dir) = engine();
    let raw = "גוף <i class='footnote'>מילהראשונה</i>\n<i class='footnote'>מילהשנייה</i> סוף";
    add_book(&mut engine, BOOK, raw, TextStorage::InIndex);
    assert!(exact(&engine, "מילהראשונה מילהשנייה").is_empty());
    assert_eq!(continuing(&engine, "גוף סוף"), [(0, true)]);
    for word in ["מילהראשונה", "מילהשנייה"] {
        let hits = exact(&engine, word);
        assert_eq!(hits.len(), 1, "{word}");
        painted_in_a_note(&hits[0], word);
    }
}

#[test]
fn note_provenance_ordinary_italics_and_superscripts_are_unchanged() {
    let (mut engine, _dir) = engine();
    add_book(
        &mut engine,
        BOOK,
        "גוף <i>מפורשת</i> <sup>12</sup> <i class='footnotes'>ניכרת</i>",
        TextStorage::InIndex,
    );
    let hits = exact(&engine, "מפורשת");
    assert_eq!(hits.len(), 1);
    assert!(!hits[0].text.contains(NOTE));
    assert!(!hits[0].text.contains(MARKER));
    assert!(hits[0].text.contains("<font color=red>מפורשת</font>"));
}

#[test]
fn note_provenance_schema_11_only_appends_a_stored_unindexed_field() {
    let old = schema_of_version(10).unwrap();
    let new = schema_of_version(11).unwrap();
    for (field, entry) in old.fields() {
        assert_eq!(new.get_field_entry(field), entry, "{}", entry.name());
    }
    assert_eq!(new.fields().count(), old.fields().count() + 1);
    let entry = new.get_field_entry(new.get_field("noteSpans").unwrap());
    assert!(
        entry.is_stored() && !entry.is_indexed() && !entry.is_fast() && !entry.has_fieldnorms()
    );
    assert_eq!(
        LINE_TEXT_VERSION, 4,
        "embedding and normalized text recipe unchanged"
    );
}

#[test]
fn note_provenance_schema_10_opens_and_accepts_writes_without_being_upgraded() {
    let dir = TempDir::new().unwrap();
    Index::create_in_dir(dir.path(), schema_of_version(10).unwrap()).unwrap();
    write_index_metadata(
        dir.path(),
        &index_metadata(10, Some(ChunkKeyRecipe::current())),
    )
    .unwrap();
    let metadata_before = fs::read(index_metadata_path(dir.path())).unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    add_book(&mut engine, BOOK, RAW, TextStorage::InIndex);
    assert!(engine.schema.get_field("noteSpans").is_err());
    let hits = exact(&engine, "מפורשת");
    assert_eq!(hits.len(), 1);
    assert!(
        !hits[0].text.contains(NOTE),
        "schema10 did not store note provenance"
    );
    assert_eq!(
        fs::read(index_metadata_path(dir.path())).unwrap(),
        metadata_before
    );
    drop(engine);
    let compatibility = check_index_compatibility(dir.path().to_string_lossy().into_owned());
    assert!(compatibility.compatible);
    assert_eq!(compatibility.found_schema_version, Some(10));
    let reopened = SearchEngine::new(dir.path().to_str().unwrap());
    let again = exact(&reopened, "מפורשת");
    assert_eq!(again[0].id, hits[0].id);
    assert_eq!(again[0].text, hits[0].text);
}

/// Same raw source indexed under both schemas: no changes to ids, text, postings,
/// deduplication hashes, fingerprints, chunk keys, or the scores of lexical queries.
#[test]
fn note_provenance_changes_display_only_across_schema_versions() {
    let mut engines = Vec::new();
    let mut dirs = Vec::new();
    let raw = format!("{RAW}\nגוף מפורשת סוף\nמְ<sup>נַ</sup>שֶּׁה <i class='footnote'>בָּרָא</i>\n<i class=footnote>ראשונה\nשנייה</i>");
    for version in [10, 11] {
        let dir = TempDir::new().unwrap();
        Index::create_in_dir(dir.path(), schema_of_version(version).unwrap()).unwrap();
        write_index_metadata(
            dir.path(),
            &index_metadata(version, Some(ChunkKeyRecipe::current())),
        )
        .unwrap();
        let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
        add_book(&mut engine, BOOK, &raw, TextStorage::InIndex);
        engines.push(engine);
        dirs.push(dir);
    }
    let snapshot = |engine: &SearchEngine| {
        let searcher = engine.index_reader.searcher();
        let schema = &engine.schema;
        let address = searcher
            .search(&AllQuery, &TopDocs::with_limit(10).order_by_score())
            .unwrap();
        let mut rows = Vec::new();
        for (_, address) in address {
            let doc = load_document(&searcher, address).unwrap();
            let columns = searcher.segment_reader(address.segment_ord).fast_fields();
            let id = doc
                .get_first(schema.get_field("id").unwrap())
                .unwrap()
                .as_u64()
                .unwrap();
            let line = engine.get_document_by_id(id).unwrap().unwrap().text;
            let columns = [
                "lineHash",
                "contentHash",
                "textHash",
                "chunkKey",
                "lineFirst",
                "lineLast",
            ]
            .map(|name| columns.u64(name).unwrap().first(address.doc_id));
            rows.push((id, line, columns));
        }
        rows.sort_by_key(|row| row.0);
        rows
    };
    assert_eq!(snapshot(&engines[0]), snapshot(&engines[1]));
    for query in [
        "מפורשת",
        "גוף מפורשת",
        "מנשה",
        "ברא",
        "ראשונה",
        "שנייה",
        "ראשונה שנייה",
    ] {
        let hits = |engine: &SearchEngine| {
            exact(engine, query)
                .into_iter()
                .map(|hit| (hit.id, hit.segment, hit.continues_to_next_line))
                .collect::<Vec<_>>()
        };
        assert_eq!(hits(&engines[0]), hits(&engines[1]), "{query}");
        let scores = |engine: &SearchEngine| {
            let (query, _) = engine
                .build_exact_query(
                    query,
                    &[],
                    &SearchText::new(false, false),
                    &std::sync::Arc::default(),
                )
                .unwrap();
            let searcher = engine.index_reader.searcher();
            let mut scores = searcher
                .search(&*query, &TopDocs::with_limit(20).order_by_score())
                .unwrap()
                .into_iter()
                .map(|(score, address)| {
                    let document = load_document(&searcher, address).unwrap();
                    (
                        document
                            .get_first(engine.schema.get_field("id").unwrap())
                            .unwrap()
                            .as_u64()
                            .unwrap(),
                        score.to_bits(),
                    )
                })
                .collect::<Vec<_>>();
            scores.sort_unstable();
            scores
        };
        assert_eq!(scores(&engines[0]), scores(&engines[1]), "{query}");
    }
}

fn line_note_fixture(dir: &TempDir) -> (rusqlite::Connection, String) {
    let path = dir.path().join("notes.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE book(id INTEGER PRIMARY KEY, title TEXT);
        INSERT INTO book VALUES(1, 'בדיקה');
        CREATE TABLE line(id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, content TEXT);
        CREATE INDEX lines_by_book ON line(bookId, lineIndex);
        CREATE TABLE line_note(lineId INTEGER, noteIndex INTEGER, charPos INTEGER, hasMarker INTEGER, body TEXT);").unwrap();
    db.execute(
        "INSERT INTO line VALUES(1,1,0,?1)",
        ["גוף<sup class=\"footnote-marker\">12</sup> סוף"],
    )
    .unwrap();
    db.execute(
        "INSERT INTO line_note VALUES(1,0,-1,1,?1)",
        ["מפורשת ניכרת"],
    )
    .unwrap();
    configure_line_source(path.to_string_lossy().into_owned()).unwrap();
    (db, RAW.to_string())
}

#[test]
fn note_provenance_library_line_note_native_path_matches_stored_html() {
    let _guard = crate::external_text_tests::guard();
    let db_dir = TempDir::new().unwrap();
    let (_db, raw) = line_note_fixture(&db_dir);
    let (mut engine, _dir) = engine();
    engine.open_index_writer().unwrap();
    let indexed = engine
        .add_library_books(
            vec![LibraryBookInput {
                source: LibraryBookSource::Library,
                attached_slug: None,
                book_id: 1,
                db_title: Some("בדיקה".into()),
                title: "ספר בדיקה".into(),
                topics: "/notes".into(),
                file_path: "id:1".into(),
                extra_facets: None,
                source_hash: None,
                text_storage: TextStorage::LibraryDb,
            }],
            &IndexingCancellationToken::new(),
        )
        .unwrap();
    engine.commit().unwrap();
    assert_eq!(indexed.len(), 1);
    assert_eq!(indexed[0].book_id, 1);
    assert_eq!(indexed[0].status, LibraryBookStatus::Indexed);
    assert_eq!(indexed[0].docs, 1);
    assert_eq!(indexed[0].text_storage, TextStorage::InIndex);
    // The native library path restores line_note bodies before indexing and stores
    // the restored text. Search-time LibraryDb reads do not restore those bodies.
    let searcher = engine.index_reader.searcher();
    for (_, address) in searcher
        .search(&AllQuery, &TopDocs::with_limit(10).order_by_score())
        .unwrap()
    {
        let doc = load_document(&searcher, address).unwrap();
        assert!(
            doc.get_first(engine.schema.get_field(TEXT_STORED_FIELD).unwrap())
                .is_some(),
            "rehydrated line_note text must actually be stored"
        );
    }
    let hits = exact(&engine, "מפורשת");
    assert_eq!(hits.len(), 1);
    assert_note(&hits[0], "מפורשת");
    assert!(hits[0]
        .text
        .contains("<otzaria-note-marker>12</otzaria-note-marker>"));
    let (mut stored, _stored_dir) = self::engine();
    add_book(&mut stored, "id:1", &raw, TextStorage::InIndex);
    assert_eq!(hits[0].text, exact(&stored, "מפורשת")[0].text);
}

#[test]
fn note_provenance_library_multiline_note_survives_spilled_economy_source() {
    let _guard = crate::external_text_tests::guard();
    let db_dir = TempDir::new().unwrap();
    let (db, _) = line_note_fixture(&db_dir);
    let body = format!(
        "הערהראשונה\n{}הערהשנייה",
        format!("{}\n", "מלל ".repeat(600)).repeat(300)
    );
    assert!(body.len() > 1 << 20, "exceed the economy text buffer");
    db.execute("UPDATE line_note SET body=?1", [&body]).unwrap();
    let (mut engine, _dir) = engine();
    engine.set_economy_indexing(true).unwrap();
    engine.open_index_writer().unwrap();
    let indexed = engine
        .add_library_books(
            vec![LibraryBookInput {
                source: LibraryBookSource::Library,
                attached_slug: None,
                book_id: 1,
                db_title: Some("בדיקה".into()),
                title: "ספר בדיקה".into(),
                topics: "/notes".into(),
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
    assert_eq!(indexed[0].text_storage, TextStorage::InIndex);
    assert_eq!(indexed[0].docs, 302);
    for query in ["הערהראשונה", "הערהשנייה"] {
        let hits = exact(&engine, query);
        assert_eq!(hits.len(), 1);
        assert_note(&hits[0], query);
    }
}

#[test]
fn note_provenance_strict_phrase_fallback_keeps_vocalized_notes() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            set_vocalized_snippets(false);
        }
    }
    let _reset = Reset;
    let (mut engine, _dir) = engine();
    let phrase = "ברא ".repeat(120).trim().to_string();
    let raw = format!("<i class=footnote>{} סוף</i>", "בָּרָא ".repeat(120));
    add_book(&mut engine, BOOK, &raw, TextStorage::InIndex);
    set_vocalized_snippets(true);
    let hits = engine
        .search_smart_lexical(
            format!("\"{phrase}\" \"{phrase}\""),
            vec![],
            10,
            0,
            SemanticLexicalMode::Fuzzy,
            0,
            ResultsOrder::Relevance,
            false,
            false,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(
        hits[0].text.starts_with("<otzaria-note>בָּרָא"),
        "{}",
        hits[0].text
    );
    assert!(hits[0].text.ends_with("</otzaria-note>…"));
    assert!(
        !hits[0].text.contains("<font"),
        "no partial quotation is highlighted"
    );
}

#[test]
fn note_provenance_stale_library_html_is_not_annotated_as_the_old_layout() {
    let _guard = crate::external_text_tests::guard();
    let db_dir = TempDir::new().unwrap();
    let (db, raw) = line_note_fixture(&db_dir);
    // LibraryDb reads the row as stored. Inline HTML is a valid source for this
    // path; the split line_note representation uses InIndex, as tested above.
    db.execute("DELETE FROM line_note", []).unwrap();
    db.execute("UPDATE line SET content=?1 WHERE id=1", [&raw])
        .unwrap();
    let (mut engine, _dir) = engine();
    add_book(&mut engine, "id:1", &raw, TextStorage::LibraryDb);
    let searcher = engine.index_reader.searcher();
    for (_, address) in searcher
        .search(&AllQuery, &TopDocs::with_limit(10).order_by_score())
        .unwrap()
    {
        let doc = load_document(&searcher, address).unwrap();
        assert!(
            doc.get_first(engine.schema.get_field(TEXT_STORED_FIELD).unwrap())
                .is_none(),
            "fixture must actually read LibraryDb"
        );
    }
    let fresh = exact(&engine, "מפורשת");
    assert_eq!(fresh.len(), 1);
    assert_note(&fresh[0], "מפורשת");
    assert!(fresh[0]
        .text
        .contains("<otzaria-note-marker>12</otzaria-note-marker>"));
    // Same searchable words, moved out of their note: lineCheck, not only lineHash,
    // must reject the old provenance before anything gets decorated.
    let changed = "גוף 12 מפורשת ניכרת סוף";
    assert_eq!(
        hebrew_query::normalize_text_for_indexing(&raw),
        hebrew_query::normalize_text_for_indexing(changed)
    );
    assert_ne!(
        crate::line_source::line_check(&raw),
        crate::line_source::line_check(changed)
    );
    db.execute("UPDATE line SET content=?1 WHERE id=1", [changed])
        .unwrap();
    let hits = exact(&engine, "מפורשת");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].text_status, TextStatus::Stale);
    assert!(!hits[0].text.contains(NOTE) && !hits[0].text.contains(MARKER));
    assert!(!hits[0].text.contains("<font"));
}

#[test]
fn note_provenance_semantic_lexical_fallback_does_not_escape_note_markup() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, BOOK, RAW, TextStorage::InIndex);
    let response = engine
        .search_semantic(
            "מפורשת".into(),
            vec![],
            10,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::Hybrid,
            None,
            false,
            false,
            None,
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap();
    assert_eq!(response.results.len(), 1);
    let hit = &response.results[0];
    assert!(hit.is_highlighted);
    assert!(
        hit.snippet_html
            .contains("<otzaria-note><font color=red>מפורשת</font>"),
        "{}",
        hit.snippet_html
    );
    assert!(!hit.snippet_html.contains("&lt;otzaria-note"));
}

// ── #114: a note body is searchable without splitting the body's phrases ──────────────

/// The shape of book 8010, line 6262 in library v41: two markers whose bodies are in
/// `line_note`, a period after the first marker and an ordinary number in the body.
const GAP_LINE: &str = "הרי שסמך על מקצת הודאתו<sup class=\"footnote-marker\">3963</sup>. \
     משמע שאין לו מגו<sup class=\"footnote-marker\">3964</sup> כדאיתא בדף 45 עמוד ב";
const GAP_NOTES: [&str; 2] = ["עיין בתשובת חכם צבי", "וכן כתב זרזיף"];

/// The line as the app and the native path index it, each body after its marker.
fn gap_rehydrated() -> String {
    GAP_LINE
        .replacen(
            "3963</sup>",
            &format!("3963</sup><i class=\"footnote\">{}</i>", GAP_NOTES[0]),
            1,
        )
        .replacen(
            "3964</sup>",
            &format!("3964</sup><i class=\"footnote\">{}</i>", GAP_NOTES[1]),
            1,
        )
}

fn gap_library(dir: &TempDir) -> rusqlite::Connection {
    let path = dir.path().join("gap.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE book(id INTEGER PRIMARY KEY, title TEXT);
        INSERT INTO book VALUES(8010, 'שלמי כהן');
        CREATE TABLE line(id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, content TEXT);
        CREATE INDEX lines_by_book ON line(bookId, lineIndex);
        CREATE TABLE line_note(lineId INTEGER, noteIndex INTEGER, charPos INTEGER, hasMarker INTEGER, body TEXT);
        INSERT INTO line VALUES(9272373, 8010, 0, '<h1>שלמי כהן</h1>');",
    )
    .unwrap();
    db.execute("INSERT INTO line VALUES(9272374, 8010, 1, ?1)", [GAP_LINE])
        .unwrap();
    for (index, body) in GAP_NOTES.iter().enumerate() {
        db.execute(
            "INSERT INTO line_note VALUES(9272374, ?1, -1, 1, ?2)",
            rusqlite::params![index as i64, body],
        )
        .unwrap();
    }
    configure_line_source(path.to_string_lossy().into_owned()).unwrap();
    db
}

fn gap_library_engine(economy: bool) -> (SearchEngine, TempDir) {
    let (mut engine, dir) = engine();
    engine.set_economy_indexing(economy).unwrap();
    engine.open_index_writer().unwrap();
    let indexed = engine
        .add_library_books(
            vec![LibraryBookInput {
                source: LibraryBookSource::Library,
                attached_slug: None,
                book_id: 8010,
                db_title: Some("שלמי כהן".into()),
                title: "שלמי כהן".into(),
                topics: "/notes".into(),
                file_path: "id:8010".into(),
                extra_facets: None,
                source_hash: None,
                text_storage: TextStorage::LibraryDb,
            }],
            &IndexingCancellationToken::new(),
        )
        .unwrap();
    engine.commit().unwrap();
    assert_eq!(indexed[0].status, LibraryBookStatus::Indexed);
    assert_eq!(indexed[0].docs, 2);
    (engine, dir)
}

/// Each word at its own position, `slop` words allowed between neighbours.
fn within(engine: &SearchEngine, words: &[&str], slop: u32) -> Vec<SearchResult> {
    engine
        .search(
            words.iter().map(|word| word.to_string()).collect(),
            vec![],
            20,
            0,
            slop,
            100,
            ResultsOrder::Catalogue,
            None,
            None,
            None,
        )
        .unwrap()
}

/// The app's word-distance search, which paints the complete occurrences it finds.
fn distance(engine: &SearchEngine, query: &str, distance: u32) -> Vec<SearchResult> {
    engine
        .search_and_count_advanced(
            query.into(),
            String::new(),
            vec![],
            20,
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
            SearchScope::WordDistance,
            SearchScope::SameParagraph,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap()
        .results
}

fn painted(hit: &SearchResult, word: &str) -> bool {
    hit.text.contains(&format!("<font color=red>{word}</font>"))
}

/// `word` is painted inside one of the line's notes, of any number.
fn painted_in_a_note(hit: &SearchResult, word: &str) {
    assert_eq!(hit.text_status, TextStatus::Ok);
    let paint = format!("<font color=red>{word}</font>");
    let found = hit.text.split(NOTE).skip(1).any(|rest| {
        rest.split_once(END_NOTE)
            .is_some_and(|(note, _)| note.contains(&paint))
    });
    assert!(found, "{word} not painted in a note: {}", hit.text);
}

fn assert_note_gap_contract(engine: &SearchEngine, label: &str) {
    // A selection that ends at the first marker.
    for slop in [0, 1] {
        let hits = within(engine, &["הרי", "שסמך", "על", "מקצת", "הודאתו"], slop);
        assert_eq!(hits.len(), 1, "{label}: ends at the marker, slop {slop}");
        assert_eq!(hits[0].segment, 1, "{label}");
    }
    // The body continues across the marker and its note.
    for slop in [0, 1] {
        let hits = within(engine, &["הודאתו", "משמע"], slop);
        assert_eq!(hits.len(), 1, "{label}: across the note, slop {slop}");
        assert_eq!(hits[0].segment, 1, "{label}");
        let hits = distance(engine, "הודאתו משמע", slop);
        assert_eq!(hits.len(), 1, "{label}: distance {slop}");
        assert_eq!(hits[0].segment, 1, "{label}");
        assert_eq!(hits[0].text_status, TextStatus::Ok, "{label}");
        assert!(painted(&hits[0], "הודאתו"), "{label}: {}", hits[0].text);
        assert!(painted(&hits[0], "משמע"), "{label}: {}", hits[0].text);
        assert!(!painted(&hits[0], "עיין"), "{label}: {}", hits[0].text);
    }
    for query in ["הודאתו. משמע", "הודאתו . משמע", "מקצת הודאתו. משמע שאין"]
    {
        let hits = exact(engine, query);
        assert_eq!(hits.len(), 1, "{label}: {query}");
        assert_eq!(hits[0].segment, 1, "{label}: {query}");
        assert!(painted(&hits[0], "משמע"), "{label}: {}", hits[0].text);
    }
    // The second marker sits between two body words as well.
    assert_eq!(exact(engine, "מגו כדאיתא").len(), 1, "{label}");
    // Words found only in a note still point at its line, inside the note.
    for word in ["זרזיף", "בתשובת"] {
        let hits = exact(engine, word);
        assert_eq!(hits.len(), 1, "{label}: {word}");
        assert_eq!(hits[0].segment, 1, "{label}: {word}");
        painted_in_a_note(&hits[0], word);
    }
    // A phrase inside one note still matches, and is painted inside it.
    let hits = exact(engine, "עיין בתשובת חכם");
    assert_eq!(hits.len(), 1, "{label}");
    painted_in_a_note(&hits[0], "בתשובת");
    // A note is neither inside the body's phrases nor joined to another note.
    for words in [
        &["הודאתו", "עיין"][..],
        &["צבי", "משמע"],
        &["צבי", "וכן"],
        &["מגו", "וכן"],
    ] {
        assert!(within(engine, words, 1).is_empty(), "{label}: {words:?}");
        assert!(
            distance(engine, &words.join(" "), 1).is_empty(),
            "{label}: {words:?}"
        );
    }
    // Even an unbounded ordered phrase stays in one body/note domain.
    // SameParagraph and any-order searches can still span both (covered below).
    assert!(
        within(engine, &["הודאתו", "זרזיף"], u32::MAX).is_empty(),
        "{label}"
    );
    // Numbers stay searchable: one in the body, and the marker's own.
    assert_eq!(
        within(engine, &["בדף", "45", "עמוד"], 0).len(),
        1,
        "{label}"
    );
    let hits = distance(engine, "בדף 45 עמוד", 0);
    assert_eq!(hits.len(), 1, "{label}");
    assert!(painted(&hits[0], "45"), "{label}: {}", hits[0].text);
    assert_eq!(exact(engine, "3963").len(), 1, "{label}");
}

#[test]
fn note_gap_library_native_paths_keep_the_body_contiguous() {
    let _guard = crate::external_text_tests::guard();
    let db_dir = TempDir::new().unwrap();
    let _db = gap_library(&db_dir);
    for economy in [false, true] {
        let (engine, _dir) = gap_library_engine(economy);
        assert_note_gap_contract(&engine, if economy { "economy" } else { "native" });
    }
}

#[test]
fn note_gap_app_paths_keep_the_body_contiguous() {
    let text = format!("<h1>שלמי כהן</h1>\n{}", gap_rehydrated());
    let (mut placed, _placed_dir) = engine();
    add_book(&mut placed, "id:8010", &text, TextStorage::InIndex);
    assert_note_gap_contract(&placed, "per book");

    let (mut batch, _batch_dir) = engine();
    let inputs = text
        .split('\n')
        .enumerate()
        .map(|(ordinal, line)| DocumentInput {
            ordinal: ordinal as u32,
            title: "שלמי כהן".into(),
            reference: String::new(),
            topics: "/notes".into(),
            text: line.into(),
            segment: ordinal as u64,
            is_pdf: false,
            file_path: "id:8010".into(),
            content_hash: None,
            text_hash: None,
            source_hash: None,
            text_vocalized: None,
            section_ordinal: None,
            extra_facets: None,
            text_storage: None,
        })
        .collect();
    batch.add_documents_batch(inputs).unwrap();
    batch.commit().unwrap();
    assert_note_gap_contract(&batch, "documents");
}

fn continuing(engine: &SearchEngine, query: &str) -> Vec<(u64, bool)> {
    exact(engine, query)
        .into_iter()
        .map(|hit| (hit.segment, hit.continues_to_next_line))
        .collect()
}

const TRAILING_NOTE: &str = "<h1>ספר</h1>\nפתיחה הרי הודאתו<sup class=\"footnote-marker\">1</sup><i class=\"footnote\">עיין שם</i>\nמשמע שאין לו";

/// A line's edges are its body words: a phrase continues past a trailing note.
#[test]
fn note_gap_body_phrase_continues_after_a_trailing_note() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, BOOK, TRAILING_NOTE, TextStorage::InIndex);
    assert_eq!(continuing(&engine, "הודאתו משמע"), [(1, true)]);
    let hits = exact(&engine, "הודאתו משמע");
    assert!(painted(&hits[0], "הודאתו"), "{}", hits[0].text);
    assert!(painted(&hits[0], "משמע"), "{}", hits[0].text);
    assert!(!painted(&hits[0], "שם"), "{}", hits[0].text);
    assert!(hits[0].text.contains(NOTE), "{}", hits[0].text);
}

#[test]
fn note_gap_note_is_not_joined_to_the_next_line() {
    let (mut engine, _dir) = engine();
    add_book(&mut engine, BOOK, TRAILING_NOTE, TextStorage::InIndex);
    assert!(continuing(&engine, "שם משמע").is_empty());
}

#[test]
fn note_gap_body_phrase_continues_into_a_line_opening_with_a_note() {
    let (mut engine, _dir) = engine();
    add_book(
        &mut engine,
        BOOK,
        "<h1>ספר</h1>\nפתיחה הרי הודאתו\n<sup class=\"footnote-marker\">1</sup><i class=\"footnote\">עיין שם</i>משמע שאין לו",
        TextStorage::InIndex,
    );
    let hits = exact(&engine, "הודאתו משמע");
    assert_eq!(
        continuing(&engine, "הודאתו משמע"),
        [(1, true)],
        "{}",
        hits[0].text
    );
    assert!(continuing(&engine, "הודאתו עיין").is_empty());
}

#[test]
fn note_gap_vocalized_phrase_reads_through_a_note() {
    let (mut engine, _dir) = engine();
    add_book(
        &mut engine,
        BOOK,
        "<h1>ספר</h1>\nהֲרֵי הוֹדָאָתוֹ<sup class=\"footnote-marker\">1</sup><i class=\"footnote\">עַיֵּן שָׁם</i>. מַשְׁמַע שֶׁאֵין",
        TextStorage::InIndex,
    );
    let hits = engine
        .search_exact(
            "הוֹדָאָתוֹ מַשְׁמַע".into(),
            vec![],
            20,
            0,
            ResultsOrder::Relevance,
            true,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(
        hits[0].text.contains("<font color=red>"),
        "{}",
        hits[0].text
    );
}

#[test]
fn note_gap_bold_phrase_reads_through_a_note() {
    let (mut engine, _dir) = engine();
    add_book(
        &mut engine,
        BOOK,
        "<h1>ספר</h1>\n<b>הרי הודאתו<sup class=\"footnote-marker\">1</sup><i class=\"footnote\">עיין שם</i>. משמע שאין</b> לו",
        TextStorage::InIndex,
    );
    let hits = engine
        .search_exact(
            "הודאתו משמע".into(),
            vec![],
            20,
            0,
            ResultsOrder::Relevance,
            false,
            false,
            None,
            None,
            Some(true),
            None,
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(painted(&hits[0], "משמע"), "{}", hits[0].text);
}

// Every writer must carry the same hard domain boundaries, including the path
// that has no cross-line anchor and the economy reader's spooled documents.
fn regression_engine(raw: &str, mode: u8) -> (SearchEngine, TempDir) {
    let (mut engine, dir) = engine();
    if mode == 2 {
        engine
            .add_document(0, "ספר", "", "/notes", raw, 0, false, BOOK, None, None)
            .unwrap();
        engine.commit().unwrap();
    } else {
        engine.set_economy_indexing(mode == 1).unwrap();
        add_book(&mut engine, BOOK, raw, TextStorage::InIndex);
    }
    (engine, dir)
}

#[test]
fn note_gap_filtered_body_words_still_occupy_positions() {
    let long = "a".repeat(200);
    for mode in 0..3 {
        for raw in [
            format!("ראשון {long} <i class='footnote'>הערה</i> שני"),
            format!("ראשון <i class='footnote'>הערה</i>{long}<i class='footnote'>אחרת</i> שני"),
        ] {
            let (engine, _dir) = regression_engine(&raw, mode);
            assert!(exact(&engine, "ראשון שני").is_empty(), "mode {mode}");
            assert_eq!(distance(&engine, "ראשון שני", 1).len(), 1, "mode {mode}");
        }
        let raw = format!("ראשון <i class='footnote'>{long}</i> שני");
        let (engine, _dir) = regression_engine(&raw, mode);
        assert_eq!(
            exact(&engine, "ראשון שני").len(),
            1,
            "filtered note, mode {mode}"
        );
    }
}

#[test]
fn note_gap_large_ordered_gaps_stay_in_one_domain() {
    let raw = format!(
        "<b><i class='footnote'>הערה פנימית</i> {} גוף סיום</b>",
        "מילוי ".repeat(100)
    );
    for mode in 0..3 {
        let (engine, _dir) = regression_engine(&raw, mode);
        for gap in [note_positions::NOTE_GAP, u32::MAX] {
            for query in ["גוף הערה", "הערה גוף"] {
                assert!(
                    distance(&engine, query, gap).is_empty(),
                    "{query}, gap {gap}, mode {mode}"
                );
            }
            for query in ["גוף סיום", "הערה פנימית"] {
                assert_eq!(
                    distance(&engine, query, gap).len(),
                    1,
                    "{query}, mode {mode}"
                );
            }
        }
        // Boundaries are persisted rather than inferred from stored snippets.
        let reopened = SearchEngine::new(_dir.path().to_str().unwrap());
        assert!(distance(&reopened, "גוף הערה", u32::MAX).is_empty());
    }
}

#[test]
fn note_gap_cross_line_allowance_cannot_reach_notes() {
    for mode in 0..2 {
        let (engine, _dir) = regression_engine("ראשון\nגוף <i class='footnote'>הערה</i>", mode);
        for gap in [note_positions::NOTE_GAP + 10, u32::MAX] {
            assert!(
                distance(&engine, "ראשון הערה", gap).is_empty(),
                "gap {gap}, mode {mode}"
            );
            assert_eq!(distance(&engine, "ראשון גוף", gap).len(), 1);
        }
    }
}

#[test]
fn note_gap_external_lines_carry_domains_without_stored_notes() {
    let _guard = crate::external_text_tests::guard();
    let db_dir = TempDir::new().unwrap();
    let _db = gap_library(&db_dir);
    for economy in [false, true] {
        let (engine, _dir) = gap_library_engine(economy);
        assert!(distance(&engine, "הודאתו זרזיף", u32::MAX).is_empty());
        assert_eq!(distance(&engine, "הודאתו משמע", u32::MAX).len(), 1);
    }
}

#[test]
fn note_gap_same_paragraph_and_any_order_can_still_span_domains() {
    let (engine, _dir) = regression_engine("גוף <i class='footnote'>הערה</i> סוף", 0);
    for (scope, any_order) in [
        (SearchScope::SameParagraph, false),
        (SearchScope::WordDistance, true),
    ] {
        let response = engine
            .search_and_count_advanced(
                "סוף הערה".into(),
                String::new(),
                vec![],
                20,
                0,
                u32::MAX,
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
                Some(any_order),
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(response.total_count, 1);
        assert_eq!(response.results.len(), 1);
    }
}

#[test]
fn note_gap_large_gaps_do_not_cap_real_body_distance() {
    let raw = format!(
        "ראשון {} שני <i class='footnote'>הערה</i>",
        "מילוי ".repeat(70_000)
    );
    let (engine, _dir) = regression_engine(&raw, 0);
    assert_eq!(distance(&engine, "ראשון שני", u32::MAX).len(), 1);
}

#[test]
fn note_gap_vocalized_and_bold_queries_obey_large_gap_boundaries() {
    let raw = "<b><i class='footnote'>הֶעָרָה פְּנִימִית</i> גּוּף סִיּוּם</b>";
    for mode in 0..3 {
        let (engine, _dir) = regression_engine(raw, mode);
        for vocalized in [false, true] {
            for bold in [false, true] {
                let query = if vocalized {
                    "גּוּף הֶעָרָה"
                } else {
                    "גוף הערה"
                };
                let response = engine
                    .search_and_count_advanced(
                        query.into(),
                        String::new(),
                        vec![],
                        20,
                        0,
                        u32::MAX,
                        0,
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                        ResultsOrder::Catalogue,
                        vocalized,
                        false,
                        SearchScope::WordDistance,
                        SearchScope::SameParagraph,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(bold),
                        None,
                    )
                    .unwrap();
                assert_eq!(
                    response.total_count, 0,
                    "mode {mode}, vocalized {vocalized}, bold {bold}"
                );
                assert!(response.results.is_empty());
            }
        }
    }
}

#[test]
fn note_gap_glued_notes_use_the_same_bold_and_plain_tokens() {
    for mode in 0..3 {
        let (engine, _dir) =
            regression_engine("<b>ראשון <i class='footnote'>הערה</i>שני</b>", mode);
        assert_eq!(exact(&engine, "ראשון שני").len(), 1);
        let response = engine
            .search_and_count_advanced(
                "ראשון שני".into(),
                String::new(),
                vec![],
                20,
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
                SearchScope::WordDistance,
                SearchScope::SameParagraph,
                None,
                None,
                None,
                None,
                None,
                Some(true),
                None,
            )
            .unwrap();
        assert_eq!(response.total_count, 1, "mode {mode}");
        assert!(painted(&response.results[0], "ראשון"));
        assert!(painted(&response.results[0], "שני"));
        // A marker and its adjacent note body retain their previous phrase behavior.
        let (numbered, _dir) = regression_engine(
            "גוף <sup class='footnote-marker'>12</sup><i class='footnote'>מפורשת ניכרת</i> סוף",
            mode,
        );
        assert_eq!(exact(&numbered, "12 מפורשת").len(), 1);
    }
}
