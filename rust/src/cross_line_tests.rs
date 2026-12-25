//! Phrases that continue from one line onto the next (`cross_line`), through the public
//! search API: matching, anchoring, what breaks a seam, counting and display.

use crate::api::search_engine::*;
use crate::cross_line::{self, LineEdges};
use std::collections::HashMap;
use tantivy::tokenizer::TextAnalyzer;
use tempfile::TempDir;

fn engine() -> (SearchEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let engine = SearchEngine::new(dir.path().to_str().unwrap());
    (engine, dir)
}

fn add_book(engine: &mut SearchEngine, order: u32, path: &str, lines: &[&str]) {
    engine
        .add_text_book_placed(
            format!("ספר {order}"),
            "/t".to_string(),
            path.to_string(),
            order,
            5,
            lines.join("\n"),
            None,
            TextStorage::InIndex,
            None,
        )
        .unwrap();
}

fn book_engine(lines: &[&str]) -> (SearchEngine, TempDir) {
    let (mut e, dir) = engine();
    add_book(&mut e, 0, "/b/0.txt", lines);
    e.commit().unwrap();
    (e, dir)
}

fn exact(e: &SearchEngine, query: &str) -> Vec<SearchResult> {
    exact_ordered(e, query, ResultsOrder::Catalogue)
}

fn exact_ordered(e: &SearchEngine, query: &str, order: ResultsOrder) -> Vec<SearchResult> {
    e.search_exact(
        query.to_string(),
        vec![],
        100,
        0,
        order,
        false,
        false,
        None,
        None,
        None,
        None,
    )
    .unwrap()
}

fn advanced(e: &SearchEngine, query: &str, distance: u32) -> Vec<SearchResult> {
    advanced_with(e, query, distance, HashMap::new(), "")
}

fn advanced_with(
    e: &SearchEngine,
    query: &str,
    distance: u32,
    options: HashMap<String, HashMap<String, bool>>,
    negative: &str,
) -> Vec<SearchResult> {
    e.search_advanced(
        query.to_string(),
        negative.to_string(),
        vec![],
        100,
        0,
        distance,
        0,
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
        None,
        None,
        None,
        None,
    )
    .unwrap()
}

fn count_advanced(e: &SearchEngine, query: &str, distance: u32) -> u32 {
    e.count_advanced(
        query.to_string(),
        String::new(),
        vec![],
        distance,
        0,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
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
    )
    .unwrap()
}

/// `(segment, continues_to_next_line)` of each hit.
fn hits(results: &[SearchResult]) -> Vec<(u64, bool)> {
    results
        .iter()
        .map(|r| (r.segment, r.continues_to_next_line))
        .collect()
}

fn analyzer(e: &SearchEngine) -> TextAnalyzer {
    e.text_analyzer_for_tests()
}

#[test]
fn gapped_match_with_repeated_middle_word_displays_both_lines() {
    let (e, _dir) = book_engine(&["אחת שתים שתים", "מילה שלש"]);
    let results = advanced(&e, "אחת שתים שלש", 1);
    assert_eq!(results.len(), 1);
    assert!(results[0].continues_to_next_line, "{}", results[0].text);
    assert!(results[0].text.contains("שלש"));
}

#[test]
fn both_readings_at_the_end_of_a_line_match_across_the_break() {
    let (e, _dir) = book_engine(&["הארץ (הוצא) [היצא]", "אתך כל החיה"]);
    assert_eq!(exact(&e, "הוצא אתך").len(), 1);
    assert_eq!(exact(&e, "היצא אתך").len(), 1);
}

#[test]
fn both_readings_at_the_start_of_a_line_match_across_the_break() {
    let (e, _dir) = book_engine(&["כל החיה", "(הוצא) [היצא] אתך"]);
    assert_eq!(exact(&e, "החיה היצא").len(), 1);
    assert_eq!(exact(&e, "החיה הוצא").len(), 1);
}

#[test]
fn acronym_expansion_across_the_break_displays_both_lines() {
    use std::io::Write;
    let (mut e, _dir) = book_engine(&["כתב רבי משה", "בן מיימון בספרו"]);
    let mut dictionary = tempfile::NamedTempFile::new().unwrap();
    dictionary
        .write_all(r#"{"רמב\"ם":["רבי משה בן מיימון"]}"#.as_bytes())
        .unwrap();
    assert!(e.set_acronyms_dictionary_path(dictionary.path().to_string_lossy().into()));
    let options = HashMap::from([(
        "רמב\"ם_0".to_string(),
        HashMap::from([("ראשי תיבות".to_string(), true)]),
    )]);
    let results = advanced_with(&e, "רמב\"ם", 0, options, "");
    assert_eq!(results.len(), 1);
    assert!(results[0].continues_to_next_line, "{}", results[0].text);
    assert!(results[0].text.contains("מיימון"));
}

#[test]
fn a_phrase_continues_onto_the_next_line() {
    let (e, _dir) = book_engine(&[
        "ויבדל בין המים אשר מתחת לרקיע ובין המים",
        "ויאמר אלהים יקוו המים",
    ]);
    let results = exact(&e, "ובין המים ויאמר אלהים");
    assert_eq!(hits(&results), [(0, true)]);
    let text = &results[0].text;
    assert_eq!(text.matches("<br>").count(), 1, "{text}");
    assert!(!text.contains('\n'), "{text}");
    for word in ["ובין", "המים", "ויאמר", "אלהים"] {
        assert!(
            text.contains(&format!("<font color=red>{word}</font>")),
            "{word} not painted: {text}"
        );
    }
    // The line break sits between the painted words of the two lines.
    assert!(text.find("ויאמר").unwrap() > text.find("<br>").unwrap());
    assert!(text.find("ובין").unwrap() < text.find("<br>").unwrap());
    assert_eq!(
        e.count_exact(
            "ובין המים ויאמר אלהים".into(),
            vec![],
            false,
            false,
            None,
            None,
            None,
        )
        .unwrap(),
        1
    );
}

#[test]
fn every_split_of_a_long_phrase_is_found() {
    let first = "אחת שתים שלש ארבע חמש שש";
    let second = "שבע שמונה תשע עשר אחת עשרה";
    let (e, _dir) = book_engine(&[first, second]);
    let words: Vec<&str> = first.split(' ').chain(second.split(' ')).collect();
    for split in 1..words.len() - 1 {
        for len in [2, 4, 8, words.len()] {
            let start = split.saturating_sub(len / 2);
            let end = (start + len).min(words.len());
            if start >= 6 || end <= 6 {
                continue;
            }
            let phrase = words[start..end].join(" ");
            assert_eq!(hits(&exact(&e, &phrase)), [(0, true)], "{phrase}");
        }
    }
    // Twelve words, six on each side: no window limit.
    assert_eq!(hits(&exact(&e, &words.join(" "))), [(0, true)]);
}

#[test]
fn numbering_markers_are_skipped_at_both_edges() {
    let (e, _dir) = book_engine(&[
        "(א) ויהי ערב ויהי בקר יום אחד {פ}",
        "(ב) ויאמר אלהים יהי רקיע",
        "[ג] וירא אלהים כי טוב:",
        "{ד} ויקרא אלהים לרקיע שמים",
    ]);
    assert_eq!(hits(&exact(&e, "יום אחד ויאמר אלהים")), [(0, true)]);
    assert_eq!(hits(&exact(&e, "יהי רקיע וירא")), [(1, true)]);
    assert_eq!(hits(&exact(&e, "כי טוב ויקרא")), [(2, true)]);
    // A marker is not a word of the text: the phrase may not run through it.
    assert!(exact(&e, "אחד פ ויאמר").is_empty());
    assert!(exact(&e, "אחד ב ויאמר").is_empty());
}

#[test]
fn headings_and_empty_lines_break_a_phrase() {
    let (e, _dir) = book_engine(&[
        "בראשית ברא אלהים",
        "<h2>פרק ב</h2>",
        "ויכלו השמים",
        "",
        "והארץ היתה תהו",
        "<h3>הלכה</h3>",
    ]);
    assert!(exact(&e, "אלהים ויכלו").is_empty());
    assert!(exact(&e, "אלהים פרק").is_empty());
    assert!(exact(&e, "ב ויכלו").is_empty());
    assert!(exact(&e, "השמים והארץ").is_empty());
    assert!(exact(&e, "תהו הלכה").is_empty());
}

#[test]
fn a_phrase_never_continues_into_another_book() {
    let (mut e, _dir) = engine();
    add_book(&mut e, 0, "/b/0.txt", &["סוף הספר הראשון"]);
    add_book(&mut e, 1, "/b/1.txt", &["תחילת הספר השני"]);
    add_book(
        &mut e,
        2,
        "/b/2.txt",
        &["עוד שורה ובה הראשון", "תחילת השורה"],
    );
    e.commit().unwrap();
    let results = exact(&e, "הראשון תחילת");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].file_path, "/b/2.txt");
    assert!(results[0].continues_to_next_line);
}

#[test]
fn the_next_line_shown_is_from_the_hit_s_own_book_when_ids_collide() {
    let (mut e, _dir) = engine();
    // Same catalogue position, so the two books' lines share ids.
    add_book(
        &mut e,
        0,
        "id:1",
        &[
            "ויבדל בין המים אשר מתחת לרקיע ובין המים",
            "ויאמר אלהים יקוו המים",
        ],
    );
    add_book(&mut e, 0, "uid:1", &["אחת", "שתיים שלוש"]);
    e.commit().unwrap();
    let results = exact(&e, "ובין המים ויאמר אלהים");
    let hit = results.iter().find(|r| r.file_path == "id:1").unwrap();
    assert!(hit.continues_to_next_line);
    assert!(hit.text.contains("<br>"), "{}", hit.text);
    assert!(hit.text.contains("ויאמר"), "{}", hit.text);
    assert!(!hit.text.contains("שתיים"), "{}", hit.text);
}

#[test]
fn a_hit_in_line_and_across_the_break_counts_once() {
    let (e, _dir) = book_engine(&["אמר רבי יוחנן דבר אמר", "רבי יוחנן אמר", "שורה אחרת"]);
    let results = exact(&e, "אמר רבי");
    // Line 0 holds the phrase in line and across the break; it is one hit, shown in line.
    assert_eq!(hits(&results), [(0, false)]);
    assert_eq!(
        e.count_exact("אמר רבי".into(), vec![], false, false, None, None, None)
            .unwrap(),
        1
    );
    let by_book = e
        .count_by_book_exact("אמר רבי".into(), vec![], false, false, None, None, None)
        .unwrap();
    assert_eq!(by_book.values().sum::<u32>(), 1);
    let page = e
        .search_and_count_exact(
            "אמר רבי".into(),
            vec![],
            10,
            0,
            ResultsOrder::Relevance,
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(page.total_count, 1);
    let grouped = e
        .search_exact(
            "דבר אמר רבי".into(),
            vec![],
            10,
            0,
            ResultsOrder::Catalogue,
            false,
            false,
            Some(ResultGrouping::SameSection),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(hits(&grouped), [(0, true)]);
    assert_eq!(grouped[0].merged_count, 1);
}

#[test]
fn in_line_hits_rank_above_cross_line_hits() {
    let (mut e, _dir) = engine();
    let mut lines = vec!["שורה ובה קריאת שמע ערבית"; 3];
    lines.push("ואחר כך קריאת");
    lines.push("שמע של שחרית");
    lines.extend(["מילים אחרות לגמרי בשורה"; 40]);
    add_book(&mut e, 0, "/b/0.txt", &lines);
    e.commit().unwrap();
    let results = exact_ordered(&e, "קריאת שמע", ResultsOrder::Relevance);
    assert_eq!(results.len(), 4);
    assert!(results[..3].iter().all(|r| !r.continues_to_next_line));
    assert_eq!(
        (results[3].segment, results[3].continues_to_next_line),
        (3, true)
    );
}

#[test]
fn word_distance_counts_the_words_of_both_lines() {
    let (e, _dir) = book_engine(&["השמים ואת הארץ", "והארץ היתה תהו ובהו"]);
    // Between השמים and היתה: ואת הארץ | והארץ — three words.
    assert!(advanced(&e, "השמים היתה", 2).is_empty());
    assert_eq!(hits(&advanced(&e, "השמים היתה", 3)), [(0, true)]);
    assert_eq!(count_advanced(&e, "השמים היתה", 3), 1);
    assert_eq!(hits(&advanced(&e, "הארץ היתה ובהו", 1)), [(0, true)]);
    assert_eq!(hits(&advanced(&e, "ואת הארץ והארץ היתה", 0)), [(0, true)]);
    // Order still matters across the break.
    assert!(advanced(&e, "היתה השמים", 5).is_empty());
}

#[test]
fn any_order_stays_within_one_line() {
    let (e, _dir) = book_engine(&["השמים ואת הארץ", "והארץ היתה תהו ובהו"]);
    let any_order = |query: &str, distance| {
        e.search_advanced(
            query.to_string(),
            String::new(),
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
            SearchScope::WordDistance,
            SearchScope::WordDistance,
            None,
            None,
            None,
            Some(true),
            None,
            None,
            None,
        )
        .unwrap()
    };
    assert_eq!(hits(&advanced(&e, "השמים היתה", 3)), [(0, true)]);
    assert!(any_order("השמים היתה", 3).is_empty());
    assert!(any_order("היתה השמים", 5).is_empty());
    assert_eq!(hits(&any_order("הארץ השמים", 1)), [(0, false)]);
}

#[test]
fn advanced_word_options_apply_across_the_break() {
    let (e, _dir) = book_engine(&["ראה כי טוב השמים", "והארץ היתה"]);
    let prefixes: HashMap<String, HashMap<String, bool>> = [(
        "ארץ_1".to_string(),
        [("קידומות".to_string(), true)].into_iter().collect(),
    )]
    .into_iter()
    .collect();
    assert!(advanced(&e, "השמים ארץ", 0).is_empty());
    assert_eq!(
        hits(&advanced_with(&e, "השמים ארץ", 0, prefixes, "")),
        [(0, true)]
    );
}

#[test]
fn a_negative_phrase_stays_inside_its_line() {
    let (mut e, _dir) = engine();
    e.set_economy_indexing(true).unwrap();
    add_book(&mut e, 0, "/b/0.txt", &["שלום עליכם מלאכי", "השרת שלום"]);
    e.commit().unwrap();
    assert_eq!(e.searcher_for_tests().segment_readers().len(), 1);
    // The negative phrase only crosses the break: it does not exclude line 0.
    let results = advanced_with(&e, "שלום", 0, HashMap::new(), "מלאכי השרת");
    assert_eq!(results.len(), 2);
}

#[test]
fn vocalized_searches_stay_inside_their_line() {
    let (e, _dir) = book_engine(&["בָּרָא אֱלֹהִים אֵת", "הַשָּׁמַיִם וְאֵת"]);
    assert_eq!(hits(&exact(&e, "את השמים")), [(0, true)]);
    let vocalized = e
        .search_exact(
            "אֵת הַשָּׁמַיִם".to_string(),
            vec![],
            10,
            0,
            ResultsOrder::Catalogue,
            true,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(vocalized.is_empty());
}

#[test]
fn pdf_pages_join_across_the_page_break_and_read_past_a_dropped_line() {
    let (mut e, _dir) = engine();
    let pages = vec![
        PdfPageInput {
            reference: "עמוד 1".into(),
            text: "שורה ראשונה בעמוד\nוזה סוף העמוד הראשון".into(),
            page_index: 0,
        },
        PdfPageInput {
            reference: "עמוד 2".into(),
            text: "המשך בעמוד השני\n!@#$%^&*()\nאחרי הזבל באה שורה".into(),
            page_index: 1,
        },
    ];
    let added = e
        .add_pdf_book_placed(
            "ספר".into(),
            "/t".into(),
            "/b/book.pdf".into(),
            3,
            5,
            pages,
            None,
        )
        .unwrap();
    // One document per page.
    assert_eq!(added, 2);
    e.commit().unwrap();
    let results = exact(&e, "הראשון המשך");
    assert_eq!(results.len(), 1);
    assert!(results[0].is_pdf && results[0].continues_to_next_line);
    assert_eq!(results[0].segment, 0);
    // A dropped line is noise inside its page, which reads on past it.
    let results = exact(&e, "השני אחרי");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].segment, 1);
    assert!(!results[0].continues_to_next_line);
}

#[test]
fn a_reindexed_book_joins_its_new_lines() {
    let (mut e, _dir) = engine();
    add_book(&mut e, 0, "/b/0.txt", &["קול דודי", "דופק פתחי"]);
    add_book(&mut e, 1, "/b/1.txt", &["קול דודי דופק"]);
    e.commit().unwrap();
    assert_eq!(exact(&e, "דודי דופק").len(), 2);
    e.delete_documents_by_file_path("/b/0.txt").unwrap();
    add_book(
        &mut e,
        0,
        "/b/0.txt",
        &["קול דודי", "<h2>הפסקה</h2>", "דופק פתחי"],
    );
    e.commit().unwrap();
    let results = exact(&e, "דודי דופק");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].file_path, "/b/1.txt");
}

#[test]
fn line_edges_agree_with_the_indexing_analyzer() {
    let (e, _dir) = engine();
    let mut analyzer = analyzer(&e);
    let cases = [
        ("(ג) ויאמר אלהים {פ}", Some((1, 2))),
        ("ויאמר אלהים", Some((0, 1))),
        ("[יא] רמב\"ם אמר (א)", Some((1, 2))),
        ("הארץ (הוצא) [היצא]", Some((0, 1))),
        ("(א)", None),
        ("", None),
        ("  ...  ", None),
    ];
    for (line, expected) in cases {
        let edges: Option<LineEdges> = cross_line::line_edges(&mut analyzer, line);
        assert_eq!(
            edges.as_ref().map(|e| (e.first, e.last)),
            expected,
            "{line:?}"
        );
    }
    // Random text: the positions match what the analyzer emits for the same words.
    let alphabet: Vec<char> = "אבגדהו זחט'\"()[]{}.,: -־abc1".chars().collect();
    let mut seed = 0x1703u64;
    for _ in 0..3000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let len = (seed >> 40) as usize % 40;
        let line: String = (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                alphabet[(seed >> 33) as usize % alphabet.len()]
            })
            .collect();
        let content = cross_line::content_range(&line);
        let mut positions = Vec::new();
        {
            let mut stream = analyzer.token_stream(&line);
            while stream.advance() {
                let t = stream.token();
                if t.offset_from >= content.start && t.offset_to <= content.end {
                    positions.push(t.position as u32);
                }
            }
        }
        let expected = positions
            .first()
            .map(|&first| (first, *positions.iter().max().unwrap()));
        let edges = cross_line::line_edges(&mut analyzer, &line);
        assert_eq!(edges.map(|e| (e.first, e.last)), expected, "{line:?}");
    }
}

#[test]
fn either_paired_reading_can_end_a_cross_line_phrase_part() {
    for pair in [
        "(הוצא) [היצא]",
        "(הוצא)[היצא]",
        "(הוצא) [היצא]:",
        "(הוצא) [היצא] {פ}",
    ] {
        let left = format!("הארץ {pair}");
        let (e, _dir) = book_engine(&[&left, "(ב) אתך כל החיה"]);
        for reading in ["הוצא", "היצא"] {
            let query = format!("{reading} אתך");
            let results = exact(&e, &query);
            assert_eq!(hits(&results), [(0, true)], "{left}: {query}");
            assert!(results[0].text.contains("הוצא"), "{}", results[0].text);
            assert!(results[0].text.contains("היצא"), "{}", results[0].text);
            assert!(results[0].text.contains("אתך"), "{}", results[0].text);
            assert_eq!(
                e.count_exact(query, vec![], false, false, None, None, None)
                    .unwrap(),
                1,
                "{left}"
            );
        }
        // The two spellings are alternatives at one position, not two words.
        assert!(exact(&e, "הוצא היצא אתך").is_empty(), "{left}");
    }
}

#[test]
fn either_paired_reading_can_start_a_cross_line_phrase_part() {
    for right in [
        "(הוצא) [היצא] אתך",
        "(הוצא)[היצא] אתך",
        "(ב) (הוצא) [היצא] אתך",
    ] {
        let (e, _dir) = book_engine(&["כל החיה {פ}", right]);
        for reading in ["הוצא", "היצא"] {
            let query = format!("החיה {reading}");
            let results = exact(&e, &query);
            assert_eq!(hits(&results), [(0, true)], "{right}: {query}");
            assert!(results[0].text.contains("הוצא"), "{}", results[0].text);
            assert!(results[0].text.contains("היצא"), "{}", results[0].text);
            assert_eq!(
                e.count_exact(query, vec![], false, false, None, None, None)
                    .unwrap(),
                1
            );
        }
        assert!(exact(&e, "החיה הוצא היצא").is_empty(), "{right}");
    }
}

#[test]
fn long_and_punctuated_paired_readings_are_preserved_across_lines() {
    for (pair, readings) in [
        ("(אריכותהכתיב) [קרי]", ["אריכותהכתיב", "קרי"]),
        ("(כתב) [אריכותהקרי]", ["כתב", "אריכותהקרי"]),
        ("(לך) [לכה־]", ["לך", "לכה"]),
        ("(ח')[ו']", ["ח'", "ו'"]),
    ] {
        let left = format!("הארץ {pair}");
        let (e, _dir) = book_engine(&[&left, "אתך"]);
        for reading in readings {
            assert_eq!(
                hits(&exact(&e, &format!("{reading} אתך"))),
                [(0, true)],
                "{left}: {reading}"
            );
        }
        let right = format!("{pair} אתך");
        let (e, _dir) = book_engine(&["הארץ", &right]);
        for reading in readings {
            assert_eq!(
                hits(&exact(&e, &format!("הארץ {reading}"))),
                [(0, true)],
                "{right}: {reading}"
            );
        }
    }
}

/// What phrases across line breaks cost on the real library: index space and
/// query time, with and without the cross-line part. Indexes every
/// `OTZARIA_XLINE_STEP`-th book of `OTZARIA_SEFORIM_DB` (default: all) into
/// `OTZARIA_XLINE_DIR`; `OTZARIA_XLINE_REUSE` keeps a built index.
#[test]
#[ignore]
fn real_library_cross_line_cost() {
    use rusqlite::{Connection, OpenFlags};
    use std::time::Instant;
    use tantivy::collector::{Count, TopDocs};
    use tantivy::Order;

    let Ok(db) = std::env::var("OTZARIA_SEFORIM_DB") else {
        return;
    };
    let step: usize = std::env::var("OTZARIA_XLINE_STEP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let dir = std::path::PathBuf::from(std::env::var("OTZARIA_XLINE_DIR").unwrap_or_else(|_| {
        std::env::temp_dir()
            .join("otzaria_xline")
            .display()
            .to_string()
    }));
    let reuse = std::env::var("OTZARIA_XLINE_REUSE").is_ok()
        && check_index_compatibility(dir.display().to_string()).compatible;
    let mut engine;
    if reuse {
        engine = SearchEngine::new(dir.to_str().unwrap());
    } else {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        engine = SearchEngine::new(dir.to_str().unwrap());
        let conn = Connection::open_with_flags(
            format!("file:{}?mode=ro", db.replace('\\', "/")),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap();
        conn.execute_batch("PRAGMA query_only=1").unwrap();
        let books: Vec<i64> = conn
            .prepare("SELECT DISTINCT bookId FROM line ORDER BY bookId")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .step_by(step)
            .collect();
        let started = Instant::now();
        let mut lines = 0usize;
        for (order, book) in books.iter().enumerate() {
            let rows: Vec<String> = conn
                .prepare_cached(
                    "SELECT CAST(lc.content AS TEXT) FROM line l LEFT JOIN line_content lc \
                     ON lc.id = l.id WHERE l.bookId = ?1 ORDER BY l.lineIndex, l.id",
                )
                .unwrap()
                .query_map([book], |r| r.get::<_, Option<String>>(0))
                .unwrap()
                .map(|r| r.unwrap().unwrap_or_default().replace('\n', " "))
                .collect();
            lines += rows.len();
            engine
                .add_text_book_placed(
                    format!("ספר {book}"),
                    "/x".into(),
                    format!("/x/{book}"),
                    order as u32,
                    5,
                    rows.join("\n"),
                    None,
                    TextStorage::InIndex,
                    None,
                )
                .unwrap();
        }
        engine.commit().unwrap();
        let indexed = started.elapsed();
        engine.optimize().unwrap();
        println!(
            "indexed {} books, {lines} lines in {:.1}s (+ optimize {:.1}s)",
            books.len(),
            indexed.as_secs_f64(),
            started.elapsed().as_secs_f64() - indexed.as_secs_f64()
        );
    }
    let searcher = engine.searcher_for_tests();
    let usage = searcher.space_usage().unwrap();
    let mut by_field: HashMap<String, u64> = HashMap::new();
    for segment in usage.segments() {
        for per_field in [
            segment.termdict(),
            segment.postings(),
            segment.positions(),
            segment.fast_fields(),
            segment.fieldnorms(),
        ] {
            for field in per_field.fields() {
                *by_field.entry(field.field_name().to_string()).or_default() +=
                    field.total().get_bytes();
            }
        }
    }
    let mb = |name: &str| by_field.get(name).copied().unwrap_or(0) as f64 / 1e6;
    println!(
        "docs {}, segments {}, index {:.1} MB; text {:.1} MB; lineEdge {:.1} MB, lineFirst {:.1} MB, lineLast {:.1} MB",
        searcher.num_docs(),
        searcher.segment_readers().len(),
        usage.total().get_bytes() as f64 / 1e6,
        mb("text"),
        mb(cross_line::LINE_EDGE_FIELD),
        mb(cross_line::LINE_FIRST_FIELD),
        mb(cross_line::LINE_LAST_FIELD),
    );

    let best_ms = |f: &dyn Fn() -> usize| {
        let mut best = f64::MAX;
        let mut value = 0;
        for _ in 0..5 {
            let t = Instant::now();
            value = f();
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
        }
        (value, best)
    };
    let phrases: &[(&str, Option<u32>)] = &[
        ("המים ויאמר", None),
        ("יום אחד ויאמר", None),
        ("ואת הארץ והארץ היתה", None),
        ("אמר רבי", None),
        ("אמר לו", None),
        ("של תורה", None),
        ("את הארץ", None),
        ("כי לא", None),
        ("על פי", None),
        ("רבי יהודה אומר", None),
        ("אמר רב יהודה אמר שמואל", None),
        ("וכו' אמר", None),
        ("ע\"ש ועיין", None),
        ("אמר אמר", None),
        ("ויהי ערב ויהי בקר יום", None),
        ("אמר רבי", Some(2)),
        ("כי לא", Some(2)),
        ("השמים היתה", Some(3)),
        ("רבי יהודה אומר", Some(1)),
    ];
    println!("phrase | distance | in-line hits, count ms, page ms | with cross-line hits, count ms, page ms | API page ms");
    for &(phrase, distance) in phrases {
        let inline = engine.phrase_query_for_tests(phrase, distance, false);
        let union = engine.phrase_query_for_tests(phrase, distance, true);
        let page = |q: &dyn tantivy::query::Query| {
            let top = TopDocs::with_limit(100).order_by_fast_field::<u64>("id", Order::Asc);
            searcher.search(q, &(top, Count)).unwrap().1
        };
        let (c_in, t_in) = best_ms(&|| searcher.search(inline.as_ref(), &Count).unwrap());
        let (_, p_in) = best_ms(&|| page(inline.as_ref()));
        let (c_un, t_un) = best_ms(&|| searcher.search(union.as_ref(), &Count).unwrap());
        let (_, p_un) = best_ms(&|| page(union.as_ref()));
        let (_, api) = best_ms(&|| match distance {
            None => engine
                .search_and_count_exact(
                    phrase.into(),
                    vec![],
                    100,
                    0,
                    ResultsOrder::Catalogue,
                    false,
                    false,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
                .results
                .len(),
            Some(d) => engine
                .search_and_count_advanced(
                    phrase.into(),
                    String::new(),
                    vec![],
                    100,
                    0,
                    d,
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
                    SearchScope::WordDistance,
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
                .len(),
        });
        println!(
            "{phrase} | {distance:?} | {c_in} {t_in:.1} {p_in:.1} | {c_un} (+{}) {t_un:.1} {p_un:.1} | {api:.1}",
            c_un - c_in
        );
    }
}

#[test]
fn repeated_middle_word_uses_the_continuation_that_completes_the_phrase() {
    let (e, _dir) = book_engine(&["אחת שתים שתים", "מילה שלש"]);
    let results = advanced(&e, "אחת שתים שלש", 1);
    assert_eq!(hits(&results), [(0, true)]);
    assert_eq!(count_advanced(&e, "אחת שתים שלש", 1), 1);
    let text = &results[0].text;
    assert!(
        text.contains("<font color=red>אחת</font> שתים <font color=red>שתים</font>"),
        "{text}"
    );
    assert!(text.contains("<br>"), "{text}");
    assert!(text.contains("<font color=red>שלש</font>"), "{text}");

    let (e, _dir) = book_engine(&["אחת שתים שתים מילה שלש"]);
    let results = advanced(&e, "אחת שתים שלש", 1);
    assert_eq!(hits(&results), [(0, false)]);
    assert!(
        results[0].text.contains("<font color=red>שלש</font>"),
        "{}",
        results[0].text
    );
    assert_eq!(results[0].text.matches("<font").count(), 3);
}

#[test]
fn a_single_acronym_renders_each_canonical_cross_line_expansion() {
    use std::io::Write as _;
    let (mut e, _dir) = book_engine(&[
        "כתב רבי משה",
        "בן מיימון בספרו",
        "אמר רבינו משה",
        "בן מימון בהלכות",
        "אמר רמב\"ם בהלכות",
        "דבר אחר",
        "כתב רבי משה מילה",
        "בן מיימון בספרו",
    ]);
    let mut dictionary = tempfile::NamedTempFile::new().unwrap();
    dictionary
        .write_all(r#"{"רמב\"ם":["רבי משה בן מיימון","רבינו משה בן מימון"]}"#.as_bytes())
        .unwrap();
    assert!(e.set_acronyms_dictionary_path(dictionary.path().to_string_lossy().into_owned()));
    let options = HashMap::from([(
        "רמב\"ם_0".to_string(),
        HashMap::from([("ראשי תיבות".to_string(), true)]),
    )]);
    // The original query's distance must not relax canonical expansions.
    let results = advanced_with(&e, "רמב\"ם", 2, options, "");
    assert_eq!(hits(&results), [(0, true), (2, true), (4, false)]);
    for (result, words) in results[..2].iter().zip([
        ["רבי", "משה", "בן", "מיימון"],
        ["רבינו", "משה", "בן", "מימון"],
    ]) {
        assert_eq!(result.text.matches("<br>").count(), 1, "{}", result.text);
        for word in words {
            assert!(
                result
                    .text
                    .contains(&format!("<font color=red>{word}</font>")),
                "{}",
                result.text
            );
        }
    }
    assert_eq!(results[2].text.matches("<font").count(), 1);
    assert!(!results[2].text.contains("<br>"));

    // Reverse expansion: the main phrase can cross, while its single-term
    // alternative is highlighted directly without attaching the next line.
    let options = HashMap::from([(
        "רבי_0".to_string(),
        HashMap::from([("ראשי תיבות".to_string(), true)]),
    )]);
    let results = advanced_with(&e, "רבי משה בן מיימון", 0, options, "");
    assert_eq!(hits(&results), [(0, true), (4, false)]);
    assert_eq!(results[1].text.matches("<font").count(), 1);
    assert!(!results[1].text.contains("<br>"));
}

#[test]
fn acronym_snippets_paint_complete_alternatives_without_stray_expansion_words() {
    use std::io::Write as _;
    let (mut e, _dir) = book_engine(&["רמב\"ם רבי משה בן מיימון משה"]);
    let mut dictionary = tempfile::NamedTempFile::new().unwrap();
    dictionary
        .write_all(r#"{"רמב\"ם":["רבי משה בן מיימון"]}"#.as_bytes())
        .unwrap();
    assert!(e.set_acronyms_dictionary_path(dictionary.path().to_string_lossy().into_owned()));
    for (query, option) in [("רמב\"ם", "רמב\"ם_0"), ("רבי משה בן מיימון", "רבי_0")]
    {
        let options = HashMap::from([(
            option.to_string(),
            HashMap::from([("ראשי תיבות".to_string(), true)]),
        )]);
        let results = advanced_with(&e, query, 0, options, "");
        assert_eq!(hits(&results), [(0, false)]);
        assert_eq!(
            results[0].text.matches("<font").count(),
            5,
            "{}",
            results[0].text
        );
        assert!(
            results[0].text.ends_with("</font> משה"),
            "{}",
            results[0].text
        );
    }
}

fn add_filtered_book(e: &mut SearchEngine, order: u32, topics: &str, text: &str, extra: &[&str]) {
    e.add_text_book_placed(
        format!("ספר {order}"),
        topics.into(),
        format!("/filter/{order}.txt"),
        order,
        5,
        text.into(),
        Some(extra.iter().map(|s| s.to_string()).collect()),
        TextStorage::InIndex,
        None,
    )
    .unwrap();
}

#[test]
fn seam_builders_preserve_facet_dimensions_and_exact_filtering() {
    use tantivy::collector::Count;
    let (mut e, _dir) = engine();
    add_filtered_book(
        &mut e,
        0,
        "/category/a",
        "אחת\nשתים",
        &["/author/a", "/era/early"],
    );
    add_filtered_book(
        &mut e,
        1,
        "/category/b",
        "אחת\nמילה שתים",
        &["/author/b", "/era/early"],
    );
    add_filtered_book(
        &mut e,
        2,
        "/category/c",
        "אחת\nשתים",
        &["/author/c", "/era/late"],
    );
    e.commit().unwrap();
    for (facets, exact, gapped) in [
        (vec!["/category/a"], 1, 1),
        (vec!["/category/a", "/category/b"], 1, 2),
        (vec!["/author/a", "/author/b", "/era/early"], 1, 2),
        (vec!["/category/a", "/era/late"], 0, 0),
        (vec!["/absent"], 0, 0),
    ] {
        let facets: Vec<String> = facets.into_iter().map(str::to_string).collect();
        for (distance, expected) in [(None, exact), (Some(2), gapped)] {
            let query = e.filtered_phrase_query_for_tests(
                "אחת שתים",
                distance,
                true,
                &facets,
                &std::sync::Arc::default(),
            );
            assert_eq!(
                e.searcher_for_tests()
                    .search(query.as_ref(), &Count)
                    .unwrap(),
                expected
            );
        }
    }
}

/// Run with --release --ignored --nocapture. Uses the real query builders,
/// so the selected facets reach the seam evaluator as well as the final AND.
#[test]
#[ignore]
fn selected_book_cross_line_cost() {
    use std::time::Instant;
    use tantivy::collector::Count;
    let (mut e, _dir) = engine();
    add_filtered_book(&mut e, 0, "/selected", "אחת שתים", &[]);
    add_filtered_book(
        &mut e,
        1,
        "/bulk",
        &vec!["אחת שתים"; 100_000].join("\n"),
        &[],
    );
    e.commit().unwrap();
    let facets = vec!["/selected".to_string()];
    for cross_line in [false, true] {
        let query = e.filtered_phrase_query_for_tests(
            "אחת שתים",
            Some(2),
            cross_line,
            &facets,
            &std::sync::Arc::default(),
        );
        let searcher = e.searcher_for_tests();
        let mut best = f64::MAX;
        for _ in 0..10 {
            let start = Instant::now();
            assert_eq!(searcher.search(query.as_ref(), &Count).unwrap(), 1);
            best = best.min(start.elapsed().as_secs_f64() * 1000.0);
        }
        println!("cross_line={cross_line} filtered query best={best:.3}ms");
    }
}

#[test]
#[ignore]
fn broad_selection_rare_continuation_cost() {
    use std::time::Instant;
    use tantivy::collector::Count;
    let (mut e, _dir) = engine();
    let mut text = vec!["אחת מילה"; 100_000].join("\n");
    text.push_str("\nשתים");
    add_filtered_book(&mut e, 0, "/broad/book", &text, &[]);
    e.commit().unwrap();
    for facets in [vec![], vec!["/broad".to_string()]] {
        let query = e.filtered_phrase_query_for_tests(
            "אחת שתים",
            Some(2),
            true,
            &facets,
            &std::sync::Arc::default(),
        );
        let searcher = e.searcher_for_tests();
        let mut best = f64::MAX;
        for _ in 0..10 {
            let start = Instant::now();
            assert_eq!(searcher.search(query.as_ref(), &Count).unwrap(), 1);
            best = best.min(start.elapsed().as_secs_f64() * 1000.0);
        }
        println!(
            "broad_selection={} rare right best={best:.3}ms",
            !facets.is_empty()
        );
    }
}
