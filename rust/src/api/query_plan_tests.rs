//! The SameSection pre-pass, the advanced plan cache and the phrase census at its
//! ceiling, end to end.

use super::*;
use std::collections::BTreeSet;
use tempfile::TempDir;

const RARE: &str = "זקנה";
const MEDIUM: &str = "פרחים";
const COMMON: [&str; 2] = ["שמשון", "כוכבים"];
const FILLER: &str = "סתמית";

/// A deterministic pseudo-random sequence (no `rand` dependency).
fn lcg(seed: u64) -> impl Iterator<Item = u64> {
    let mut state = seed;
    std::iter::repeat_with(move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state >> 33
    })
}

/// One book as written: its catalogue order, topic and lines (`None` for a heading).
struct Book {
    order: u32,
    topic: &'static str,
    lines: Vec<Option<Vec<&'static str>>>,
}

impl Book {
    fn text(&self) -> String {
        let mut text = String::from("<h1>ספר</h1>");
        let mut heading = 0;
        for line in &self.lines {
            text.push('\n');
            match line {
                None => {
                    heading += 1;
                    text.push_str(&format!("<h2>פרק {heading}</h2>"));
                }
                Some(words) => text.push_str(&words.join(" ")),
            }
        }
        text
    }

    fn id(&self, line: usize) -> u64 {
        // The `<h1>` is line 0; ids are ((order + 1) << 32) + line + 1.
        ((u64::from(self.order) + 1) << 32) + line as u64 + 2
    }
}

/// Many books, one segment each: a rare word in a few sections, common words in most.
fn section_library() -> (SearchEngine, TempDir, Vec<Book>) {
    let dir = TempDir::new().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    engine
        .writer_mut()
        .unwrap()
        .set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    let mut rng = lcg(11);
    let mut books = Vec::new();
    for order in 0..12u32 {
        let mut lines = Vec::new();
        for _ in 0..8 {
            lines.push(None);
            for _ in 0..(1 + rng.next().unwrap() % 4) {
                let mut words = vec![FILLER];
                let roll = rng.next().unwrap() % 100;
                if roll < 3 {
                    words.push(RARE);
                }
                if roll.is_multiple_of(7) {
                    words.push(MEDIUM);
                }
                for word in COMMON {
                    if rng.next().unwrap() % 100 < 45 {
                        words.push(word);
                    }
                }
                lines.push(Some(words));
            }
        }
        let book = Book {
            order,
            topic: if order % 3 == 0 { "/other" } else { "/root" },
            lines,
        };
        engine
            .add_text_book_placed(
                format!("ספר {order}"),
                book.topic.into(),
                format!("/books/{order}.txt"),
                order,
                0,
                book.text(),
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        books.push(book);
    }
    (engine, dir, books)
}

/// The lines carrying a query word inside a section holding `min` of the distinct words.
fn expected(books: &[Book], words: &[&str], min: usize, topic: Option<&str>) -> BTreeSet<u64> {
    let distinct: BTreeSet<&str> = words.iter().copied().collect();
    let mut ids = BTreeSet::new();
    for book in books.iter().filter(|b| topic.is_none_or(|t| b.topic == t)) {
        let mut start = 0;
        while start < book.lines.len() {
            let end = (start + 1..book.lines.len())
                .find(|&i| book.lines[i].is_none())
                .unwrap_or(book.lines.len());
            let has = |line: &Option<Vec<&str>>, word: &str| {
                line.as_ref().is_some_and(|l| l.contains(&word))
            };
            let held = distinct
                .iter()
                .filter(|w| book.lines[start..end].iter().any(|l| has(l, w)))
                .count();
            if held >= min {
                for line in start..end {
                    if distinct.iter().any(|w| has(&book.lines[line], w)) {
                        ids.insert(book.id(line));
                    }
                }
            }
            start = end;
        }
    }
    ids
}

fn section_search(
    engine: &SearchEngine,
    query: &str,
    facets: &[&str],
    mode: WordMatchMode,
    count: Option<u32>,
) -> (BTreeSet<u64>, u32) {
    let facets: Vec<String> = facets.iter().map(|f| f.to_string()).collect();
    let page = engine
        .search_and_count_advanced(
            query.into(),
            String::new(),
            facets,
            10_000,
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
            SearchScope::SameSection,
            SearchScope::SameSection,
            None,
            Some(mode),
            count,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(!page.truncated);
    (
        page.results.iter().map(|r| r.id).collect(),
        page.total_count,
    )
}

#[test]
fn section_pre_pass_matches_a_brute_force_oracle_over_many_segments() {
    let (engine, _dir, books) = section_library();
    assert!(engine.index_reader.searcher().segment_readers().len() >= 12);
    let queries: [&[&str]; 4] = [
        &[RARE, COMMON[0], COMMON[1]],
        &[COMMON[1], MEDIUM, RARE, COMMON[0]],
        &[COMMON[0], RARE, COMMON[0]],
        &[MEDIUM, COMMON[1]],
    ];
    // (label, count): All, MostWords, AtLeast(2), AtLeast(3), AnyWord.
    let modes = [
        ("all", None),
        ("most", None),
        ("least", Some(2)),
        ("least", Some(3)),
        ("any", None),
    ];
    let mode_of = |label: &str| match label {
        "all" => WordMatchMode::All,
        "most" => WordMatchMode::MostWords,
        "least" => WordMatchMode::AtLeast,
        _ => WordMatchMode::AnyWord,
    };
    for words in queries {
        let distinct = words.iter().collect::<BTreeSet<_>>().len();
        for (mode, count) in modes {
            let min = match mode {
                "all" => distinct,
                "most" => distinct / 2 + 1,
                "least" => count.unwrap() as usize,
                _ => 1,
            }
            .min(distinct);
            for topic in [None, Some("/root")] {
                let facets: Vec<&str> = topic.into_iter().collect();
                let want = expected(&books, words, min, topic);
                // Every word order gives the same lines.
                for rotation in 0..words.len() {
                    let mut ordered = words.to_vec();
                    ordered.rotate_left(rotation);
                    let (got, total) =
                        section_search(&engine, &ordered.join(" "), &facets, mode_of(mode), count);
                    assert_eq!(got, want, "{ordered:?} {mode:?} {count:?} {topic:?}");
                    assert_eq!(total as usize, want.len());
                }
            }
        }
    }
    // The fixture does exercise both outcomes.
    assert!(!expected(&books, &[RARE, COMMON[0], COMMON[1]], 3, None).is_empty());
    assert!(expected(&books, &[RARE, MEDIUM, COMMON[0], COMMON[1]], 4, None).len() < 40);
}

#[test]
fn section_pre_pass_scans_the_rarest_word_first() {
    let (engine, _dir, books) = section_library();
    let words = [COMMON[0], COMMON[1], RARE];
    crate::section_scope::stats::take();
    let (got, _) = section_search(&engine, &words.join(" "), &[], WordMatchMode::All, None);
    assert_eq!(got, expected(&books, &words, 3, None));
    let (scans, peak) = crate::section_scope::stats::take();
    assert_eq!(scans, 3);
    let rare_sections = books
        .iter()
        .flat_map(|b| {
            let mut section = 0;
            b.lines.iter().filter_map(move |line| match line {
                None => {
                    section += 1;
                    None
                }
                Some(words) => words.contains(&RARE).then_some((b.order, section)),
            })
        })
        .collect::<BTreeSet<_>>()
        .len();
    // Never more than the rare word's sections, held twice while filtering by them.
    assert!(peak <= 2 * rare_sections, "{peak} > 2 × {rare_sections}");
}
