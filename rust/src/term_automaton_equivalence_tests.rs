//! Equivalence of the `regex-automata` term DFAs with `tantivy_fst::Regex`:
//! for every pattern the query builders emit — every option combination,
//! spelling, typo variants, partial words, nikud, quotes — both engines must
//! select exactly the same terms from a dictionary built to exercise them.

use std::collections::{BTreeSet, HashMap};

use tantivy_fst::{Automaton, IntoStreamer, Map, Streamer};

use crate::hebrew_query::{
    normalize_for_index, prepare_advanced_query, prepare_advanced_query_vocalized,
    split_query_words, VocalizedFlags, WordPattern,
};
use crate::term_automaton::{compile_branches, compile_pattern};

const GP: &str = "קידומות דקדוקיות";
const GS: &str = "סיומות דקדוקיות";
const P: &str = "קידומות";
const SU: &str = "סיומות";
const SP: &str = "כתיב מלא/חסר";
const PA: &str = "חלק ממילה";
const TY: &str = "שגיאות כתיב";
const IQ: &str = "התעלם מגרשיים";
const AP: &str = "קידומות ארמיות";
const AS: &str = "סיומות ארמיות";
const NK: &str = "ניקוד";

const WORDS: &[&str] = &[
    "שבת",
    "אמר",
    "תורה",
    "מלך",
    "ארץ",
    "מצוה",
    "מצווה",
    "קודש",
    "קדש",
    "תפלה",
    "תפילה",
    "ית",
    "בית",
    "אב",
    "ב",
    "רמב\"ם",
    "רמבם",
    "ר'",
    "יהודה",
    "ירושלים",
    "ברכות",
    "השם",
    "קידוש",
    "זימון",
    "ספר",
    "משה",
    "חכמים",
    "מלכא",
    "שבתא",
    "דאמר",
    "ובשבתות",
    "שבתות",
    "תוס'",
];

const PREFIXES: &[&str] = &[
    "", "ו", "ב", "ה", "ש", "כש", "וכש", "ד", "דא", "א", "ל", "מ", "וב", "ול", "וה", "שב", "מה",
    "בה", "כ", "לה", "ושב", "כשה",
];

const SUFFIXES: &[&str] = &[
    "",
    "ו",
    "י",
    "ה",
    "ים",
    "ות",
    "ותיו",
    "יהם",
    "תי",
    "ת",
    "תם",
    "נו",
    "א",
    "ין",
    "ותיהם",
    "ך",
    "תא",
    "יות",
    "כם",
];

const LETTERS: &[char] = &[
    'א', 'ב', 'ג', 'ד', 'ה', 'ו', 'ז', 'ח', 'ט', 'י', 'כ', 'ך', 'ל', 'מ', 'ם', 'נ', 'ן', 'ס', 'ע',
    'פ', 'ף', 'צ', 'ץ', 'ק', 'ר', 'ש', 'ת', '"', '\'',
];

fn non_final(c: char) -> char {
    match c {
        'ך' => 'כ',
        'ם' => 'מ',
        'ן' => 'נ',
        'ף' => 'פ',
        'ץ' => 'צ',
        c => c,
    }
}

/// A deterministic dictionary: affixed and edited forms of [`WORDS`], some
/// vocalized surfaces, and pseudo-random strings over the Hebrew alphabet.
fn dictionary() -> Map<Vec<u8>> {
    let mut terms: BTreeSet<String> = BTreeSet::new();
    for word in WORDS {
        let chars: Vec<char> = word.chars().collect();
        let mut stems = vec![word.to_string()];
        let last = *chars.last().unwrap();
        if non_final(last) != last || last == 'ה' {
            let mut stem: String = chars[..chars.len() - 1].iter().collect();
            if last != 'ה' {
                stem.push(non_final(last));
            }
            stems.push(stem);
        }
        for stem in &stems {
            for prefix in PREFIXES {
                for suffix in SUFFIXES {
                    terms.insert(format!("{prefix}{stem}{suffix}"));
                }
            }
        }
        for i in 0..chars.len() {
            let mut deleted = chars.clone();
            deleted.remove(i);
            terms.insert(deleted.iter().collect());
            for &c in LETTERS {
                let mut substituted = chars.clone();
                substituted[i] = c;
                terms.insert(substituted.iter().collect());
            }
        }
        for i in 0..=chars.len() {
            for &c in LETTERS {
                let mut inserted = chars.clone();
                inserted.insert(i, c);
                terms.insert(inserted.iter().collect());
            }
        }
    }
    for vocalized in [
        "שַׁבָּת",
        "בְּשַׁבָּת",
        "וּבַשַּׁבָּת",
        "אָמַר",
        "וַיֹּאמֶר",
        "תּוֹרָה",
        "בָּרָ\u{0307}א",
        "שַׁבָּ֑ת",
        "מֶלֶךְ",
    ] {
        terms.insert(vocalized.to_string());
    }
    for other in ["abc", "x1", "x12", "ספר1", "123"] {
        terms.insert(other.to_string());
    }
    let mut seed: u64 = 0x5eed;
    for _ in 0..4000 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let len = 2 + (seed >> 59) as usize % 7;
        let s: String = (0..len)
            .map(|i| LETTERS[((seed >> (i * 5)) as usize) % LETTERS.len()])
            .collect();
        terms.insert(s);
    }
    terms.retain(|t| !t.is_empty());
    Map::from_iter(terms.into_iter().map(|t| (t, 0u64))).unwrap()
}

fn search<A: Automaton>(map: &Map<Vec<u8>>, automaton: &A) -> BTreeSet<Vec<u8>> {
    let mut out = BTreeSet::new();
    let mut stream = map.search(automaton).into_stream();
    while let Some((key, _)) = stream.next() {
        out.insert(key.to_vec());
    }
    out
}

fn options(query: &str, flags: &[&str]) -> HashMap<String, HashMap<String, bool>> {
    let words = split_query_words(&normalize_for_index(query));
    words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            (
                format!("{w}_{i}"),
                flags.iter().map(|f| (f.to_string(), true)).collect(),
            )
        })
        .collect()
}

/// Every word pattern of the builder over the query × option matrix.
/// `heavy` adds the widest combinations (spelling × typo × windows), whose
/// tantivy-fst reference compiles take minutes in a debug build.
fn builder_patterns(heavy: bool) -> Vec<(String, WordPattern)> {
    let light: &[&[&str]] = &[
        &[],
        &[GP],
        &[GS],
        &[GP, GS],
        &[P],
        &[SU],
        &[P, SU],
        &[PA],
        &[SP],
        &[TY],
        &[IQ],
        &[GP, GS, SP],
        &[GP, TY],
        &[GS, TY],
        &[P, GS],
        &[GP, SU],
        &[AP],
        &[AS],
        &[AP, AS],
        &[AP, AS, GS],
        &[AP, SP],
        &[IQ, GP, GS],
    ];
    let wide: &[&[&str]] = &[&[GP, GS, SP, TY], &[P, SU, SP, TY], &[SP, TY], &[PA, TY]];
    let combos: Vec<&[&str]> = if heavy {
        light.iter().chain(wide).copied().collect()
    } else {
        light
            .iter()
            .copied()
            .filter(|c| !wide.contains(c))
            .collect()
    };
    let queries = [
        "שבת",
        "אמר",
        "תורה",
        "מלך",
        "ארץ",
        "מצוה",
        "קודש",
        "ית",
        "אב",
        "ב",
        "רמב\"ם",
        "ר' יהודה",
        "שבת קודש",
        "קידוש השם",
        "ובשבתות",
        "תוס'",
    ];
    let mut out = Vec::new();
    for query in queries {
        for flags in &combos {
            let advanced = prepare_advanced_query(
                query,
                0,
                &HashMap::new(),
                &HashMap::new(),
                &options(query, flags),
            );
            for (i, pattern) in advanced.regex_terms.into_iter().enumerate() {
                out.push((format!("{query} {flags:?} word {i}"), pattern));
            }
        }
    }
    let alternatives: HashMap<u32, Vec<String>> = HashMap::from([(0, vec!["שבתא".to_string()])]);
    for flags in [&[TY][..], &[GP, GS], &[SP]] {
        let advanced = prepare_advanced_query(
            "שבת",
            0,
            &HashMap::new(),
            &alternatives,
            &options("שבת", flags),
        );
        out.push((
            format!("שבת+alt {flags:?}"),
            advanced.regex_terms[0].clone(),
        ));
    }
    for (query, flags) in [
        ("שַׁבָּת", &[][..]),
        ("שַׁבָּת", &[GP, GS]),
        ("שַׁבָּת", &[P, SU]),
        ("שַׁבָּת", &[SP, TY]),
        ("אָמַר", &[NK, GP]),
        ("וַיֹּאמֶר", &[PA]),
    ] {
        let words = split_query_words(&crate::hebrew_query::normalize_for_index_vocalized(query));
        let opts: HashMap<String, HashMap<String, bool>> = words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                (
                    format!("{w}_{i}"),
                    flags.iter().map(|f| (f.to_string(), true)).collect(),
                )
            })
            .collect();
        let advanced = prepare_advanced_query_vocalized(
            query,
            0,
            &HashMap::new(),
            &HashMap::new(),
            &opts,
            &VocalizedFlags::new(true, false),
        );
        for (i, pattern) in advanced.regex_terms.into_iter().enumerate() {
            out.push((format!("vocalized {query} {flags:?} word {i}"), pattern));
        }
    }
    for raw in [
        ".*ספר",
        "x[0-9]+",
        "(?i)ABC",
        "ספר.{0,3}",
        "[^א]{2}",
        "(?:שבת|אמר)(?:ו|י)?",
    ] {
        out.push((format!("raw {raw}"), WordPattern::parse(raw)));
    }
    out
}

#[test]
fn regex_automata_terms_equal_tantivy_fst_terms() {
    assert_equivalent(false, 2_000);
}

/// The full matrix; run in release: `cargo test --release -- --ignored equivalent`.
#[test]
#[ignore]
fn regex_automata_terms_equal_tantivy_fst_terms_wide() {
    assert_equivalent(true, usize::MAX);
}

/// `joined_limit` skips the joined-pattern comparison above that many chars.
fn assert_equivalent(heavy: bool, joined_limit: usize) {
    let map = dictionary();
    let mut checked = 0usize;
    for (name, pattern) in builder_patterns(heavy) {
        let branches = pattern.branches();
        let old: Vec<tantivy_fst::Regex> = branches
            .iter()
            .map(|b| tantivy_fst::Regex::new(b).unwrap_or_else(|e| panic!("{name}: {b:?}: {e}")))
            .collect();
        let mut expected: BTreeSet<Vec<u8>> = BTreeSet::new();
        for regex in &old {
            expected.extend(search(&map, regex));
        }
        let automata = compile_branches(branches).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut actual: BTreeSet<Vec<u8>> = BTreeSet::new();
        for part in &automata.parts {
            actual.extend(search(&map, part.as_ref()));
        }
        assert_eq!(
            actual.len(),
            expected.len(),
            "{name}: term count differs (branches {branches:?})"
        );
        assert_eq!(actual, expected, "{name}: term sets differ");
        for term in &actual {
            let first_old = old.iter().position(|re| {
                let mut state = re.start();
                for &b in term {
                    state = re.accept(&state, b);
                }
                re.is_match(&state)
            });
            let first_new = automata.parts.iter().find_map(|p| p.matched_branch(term));
            assert_eq!(
                first_new,
                first_old,
                "{name}: branch of {:?}",
                String::from_utf8_lossy(term)
            );
        }
        let joined = pattern.joined();
        if joined.chars().count() > joined_limit {
            checked += 1;
            continue;
        }
        if let Ok(old_joined) = tantivy_fst::Regex::new(&joined) {
            let new_joined = compile_pattern(&joined).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(
                search(&map, new_joined.as_ref()),
                search(&map, &old_joined),
                "{name}: joined pattern differs"
            );
        }
        checked += 1;
    }
    assert!(checked > 400, "only {checked} patterns checked");
}

/// The bounded fan-in collection against a verbatim copy of the algorithm it
/// replaced (all scans buffered, then merged): same terms, branches,
/// frequencies, order and truncation flag in every case.
mod collection {
    use std::collections::HashMap;
    use std::sync::Arc;

    use tantivy::InvertedIndexReader;

    use crate::lexical_cancellation::LexicalFlag;
    use crate::quote_expansion::QuoteTransparent;
    use crate::term_automaton::{
        build_split, build_uncached, collect_ranked_in_scope, collect_ranked_in_scope_with_stats,
        compile_pattern, quote_transparent_branch, sort_ranked, CollectStats, RankedTerm, ScanMode,
        SegmentTermScope, TermAutomata, COLLECT_CAP,
    };

    type Collected = (Vec<RankedTerm>, bool);

    // ---- The previous algorithm, verbatim. ----

    type ScanHits = (Vec<(String, usize, u32)>, bool);

    fn reference<T>(
        segments: &[Arc<InvertedIndexReader>],
        automata: &TermAutomata,
        extra: &[T],
        cap: usize,
        scope: Option<&[SegmentTermScope]>,
    ) -> Collected
    where
        T: tantivy_fst::Automaton + Sync,
        T::State: Clone,
    {
        reference_in_mode(segments, automata, extra, cap, ScanMode::Inline, scope)
    }

    fn reference_in_mode<T>(
        segments: &[Arc<InvertedIndexReader>],
        automata: &TermAutomata,
        extra: &[T],
        cap: usize,
        mode: ScanMode,
        scope: Option<&[SegmentTermScope]>,
    ) -> Collected
    where
        T: tantivy_fst::Automaton + Sync,
        T::State: Clone,
    {
        use rayon::prelude::*;

        let cancellation = &LexicalFlag::default();
        let branches: usize = automata.parts.iter().map(|p| p.branch_count()).sum();
        let sources = automata.parts.len() + extra.len();
        let pairs: Vec<(usize, usize)> = (0..sources)
            .flat_map(|a| (0..segments.len()).map(move |s| (a, s)))
            .collect();
        let scan_pair = |&(source, segment): &(usize, usize)| {
            let inverted = &segments[segment];
            let scope = scope.map(|scope| &scope[segment]);
            if let Some(part) = automata.parts.get(source) {
                let single = (part.branch_count() == 1).then_some(part.first_branch);
                ref_scan(inverted, part.as_ref(), cap, scope, cancellation, |term| {
                    single.or_else(|| quote_transparent_branch(part, term))
                })
            } else {
                let branch = branches + (source - automata.parts.len());
                ref_scan(
                    inverted,
                    &extra[source - automata.parts.len()],
                    cap,
                    scope,
                    cancellation,
                    |_| Some(branch),
                )
            }
        };
        let scans: Vec<ScanHits> = if matches!(mode, ScanMode::Inline) {
            pairs
                .iter()
                .map(scan_pair)
                .collect::<tantivy::Result<_>>()
                .unwrap()
        } else {
            pairs
                .par_iter()
                .map(scan_pair)
                .collect::<tantivy::Result<_>>()
                .unwrap()
        };

        let mut capped = false;
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut ranked: Vec<RankedTerm> = Vec::new();
        for (hits, scan_capped) in scans {
            capped |= scan_capped;
            for (term, branch, doc_freq) in hits {
                match index.get(&term) {
                    Some(&i) => {
                        let entry = &mut ranked[i];
                        entry.doc_freq += u64::from(doc_freq);
                        entry.branch = entry.branch.min(branch);
                    }
                    None if ranked.len() >= cap => capped = true,
                    None => {
                        index.insert(term.clone(), ranked.len());
                        ranked.push(RankedTerm {
                            term,
                            branch,
                            doc_freq: u64::from(doc_freq),
                        });
                    }
                }
            }
        }
        drop(index);
        if capped {
            drop(ranked);
            let ranked = ref_in_branch_order(segments, automata, extra, cap, scope, cancellation);
            return (sort_ranked(ranked), true);
        }
        (sort_ranked(ranked), false)
    }

    fn ref_in_branch_order<T>(
        segments: &[Arc<InvertedIndexReader>],
        automata: &TermAutomata,
        extra: &[T],
        cap: usize,
        scope: Option<&[SegmentTermScope]>,
        cancellation: &LexicalFlag,
    ) -> Vec<RankedTerm>
    where
        T: tantivy_fst::Automaton + Sync,
        T::State: Clone,
    {
        let mut index = HashMap::new();
        let mut ranked = Vec::new();
        let mut branch = 0;
        for part in &automata.parts {
            for pattern in &part.branches {
                if ranked.len() >= cap {
                    return ranked;
                }
                let dfa = compile_pattern(pattern).unwrap();
                let (i, r) = (&mut index, &mut ranked);
                ref_one_branch(
                    segments,
                    dfa.as_ref(),
                    branch,
                    cap,
                    scope,
                    cancellation,
                    i,
                    r,
                );
                branch += 1;
            }
        }
        for automaton in extra {
            if ranked.len() >= cap {
                break;
            }
            let (i, r) = (&mut index, &mut ranked);
            ref_one_branch(segments, automaton, branch, cap, scope, cancellation, i, r);
            branch += 1;
        }
        ranked
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_one_branch<A>(
        segments: &[Arc<InvertedIndexReader>],
        automaton: &A,
        branch: usize,
        cap: usize,
        scope: Option<&[SegmentTermScope]>,
        cancellation: &LexicalFlag,
        index: &mut HashMap<String, usize>,
        ranked: &mut Vec<RankedTerm>,
    ) where
        A: tantivy_fst::Automaton + Sync,
        A::State: Clone,
    {
        for (segment, inverted) in segments.iter().enumerate() {
            let scope = scope.map(|scope| &scope[segment]);
            if scope.is_some_and(SegmentTermScope::is_empty) {
                continue;
            }
            let mut stream = inverted
                .terms()
                .search(QuoteTransparent::new(automaton))
                .into_stream()
                .unwrap();
            let mut visited = 0;
            while stream.advance() {
                if visited >= cap {
                    break;
                }
                visited += 1;
                let Ok(term) = std::str::from_utf8(stream.key()) else {
                    continue;
                };
                if let Some(scope) = scope {
                    if !scope
                        .contains_term(inverted, stream.value(), cancellation)
                        .unwrap()
                    {
                        continue;
                    }
                }
                match index.get(term) {
                    Some(&i) => {
                        let entry = &mut ranked[i];
                        if entry.branch == branch {
                            entry.doc_freq += u64::from(stream.value().doc_freq);
                        }
                    }
                    None if ranked.len() < cap => {
                        index.insert(term.to_owned(), ranked.len());
                        ranked.push(RankedTerm {
                            term: term.to_owned(),
                            branch,
                            doc_freq: u64::from(stream.value().doc_freq),
                        });
                    }
                    None => {}
                }
            }
        }
    }

    fn ref_scan<A>(
        inverted: &InvertedIndexReader,
        automaton: &A,
        cap: usize,
        scope: Option<&SegmentTermScope>,
        cancellation: &LexicalFlag,
        branch_of: impl Fn(&[u8]) -> Option<usize>,
    ) -> tantivy::Result<ScanHits>
    where
        A: tantivy_fst::Automaton,
        A::State: Clone,
    {
        let mut hits = Vec::new();
        if scope.is_some_and(SegmentTermScope::is_empty) {
            return Ok((hits, false));
        }
        let mut stream = inverted
            .terms()
            .search(QuoteTransparent::new(automaton))
            .into_stream()?;
        let mut visited = 0;
        while stream.advance() {
            if visited >= cap {
                return Ok((hits, true));
            }
            visited += 1;
            let key = stream.key();
            if let (Ok(term), Some(branch)) = (std::str::from_utf8(key), branch_of(key)) {
                if let Some(scope) = scope {
                    if !scope.contains_term(inverted, stream.value(), cancellation)? {
                        continue;
                    }
                }
                hits.push((term.to_string(), branch, stream.value().doc_freq));
            }
        }
        Ok((hits, false))
    }

    // ---- Fixtures. ----

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// A vocabulary shared by every segment: short Latin and Hebrew strings,
    /// some with a quote mark (the scans are quote-transparent).
    fn vocabulary(size: usize, seed: u64) -> Vec<String> {
        const LETTERS: &[&str] = &["a", "b", "c", "d", "e", "א", "ב", "ש", "\""];
        let mut rng = Lcg(seed);
        let mut terms = std::collections::BTreeSet::new();
        while terms.len() < size {
            let len = 1 + rng.below(5);
            let term: String = (0..len)
                .map(|_| LETTERS[rng.below(LETTERS.len())])
                .collect();
            if term.trim_matches('"').is_empty() {
                continue;
            }
            terms.insert(term);
        }
        terms.into_iter().collect()
    }

    /// `segments` segments over `vocabulary`: each takes an overlapping random
    /// share plus a few terms of its own; some terms repeat (doc_freq > 1).
    fn overlapping_segments(
        segments: usize,
        vocabulary: &[String],
        share: usize,
        seed: u64,
    ) -> Vec<Vec<String>> {
        let mut rng = Lcg(seed);
        (0..segments)
            .map(|s| {
                let mut docs: Vec<String> = (0..share)
                    .map(|_| vocabulary[rng.below(vocabulary.len())].clone())
                    .collect();
                docs.extend((0..3).map(|i| format!("seg{s}x{i}")));
                docs
            })
            .collect()
    }

    fn index_segments(batches: &[Vec<String>]) -> Vec<Arc<InvertedIndexReader>> {
        let mut schema = tantivy::schema::Schema::builder();
        let field = schema.add_text_field("term", tantivy::schema::STRING);
        let index = tantivy::Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 50_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for batch in batches {
            for term in batch {
                writer
                    .add_document(tantivy::doc!(field => term.as_str()))
                    .unwrap();
            }
            writer.commit().unwrap();
        }
        let reader = index.reader().unwrap();
        let segments: Vec<_> = reader
            .searcher()
            .segment_readers()
            .iter()
            .map(|s| s.inverted_index(field).unwrap())
            .collect();
        assert_eq!(segments.len(), batches.len());
        segments
    }

    /// Mixed scopes: whole segments, sparse document selections, empty ones.
    fn mixed_scope(batches: &[Vec<String>]) -> Vec<SegmentTermScope> {
        batches
            .iter()
            .enumerate()
            .map(|(i, docs)| match i % 3 {
                0 => SegmentTermScope::All,
                1 => SegmentTermScope::Documents((0..docs.len() as u32).step_by(4).collect()),
                _ => SegmentTermScope::Documents(Vec::new()),
            })
            .collect()
    }

    fn pool(threads: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap()
    }

    /// Enrolled in the peak counter; only `peak` may use it, or tests running
    /// alongside would count toward its measurement.
    fn measured_pool(threads: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .start_handler(|_| crate::allocation_counter::enroll_thread_for_peak())
            .build()
            .unwrap()
    }

    fn run<T>(
        segments: &[Arc<InvertedIndexReader>],
        automata: &TermAutomata,
        extra: &[T],
        cap: usize,
        mode: ScanMode,
        scope: Option<&[SegmentTermScope]>,
    ) -> (Collected, CollectStats)
    where
        T: tantivy_fst::Automaton + Sync,
        T::State: Clone,
    {
        let mut stats = CollectStats::default();
        let collected = collect_ranked_in_scope_with_stats(
            segments,
            automata,
            extra,
            cap,
            mode,
            scope,
            &LexicalFlag::default(),
            &mut stats,
        )
        .unwrap();
        (collected, stats)
    }

    /// Queries over the fixture alphabet: broad unions, priority branches
    /// that overlap broader ones, quoted spellings, and split DFAs.
    fn queries() -> Vec<(&'static str, TermAutomata)> {
        let owned = |b: &[&str]| b.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut out = Vec::new();
        for (name, branches) in [
            ("all", &[".*"][..]),
            ("prefix", &["a.*"]),
            ("priority", &["ab", "a.{0,2}", ".*b", ".*"]),
            ("hebrew", &["ש.*", ".{0,1}ב.*"]),
            ("quoted", &["abc", "ab.", "a.*"]),
            ("narrow", &["(?:a|b)(?:c|d)"]),
        ] {
            out.push((name, build_uncached(&owned(branches)).unwrap()));
        }
        out.push((
            "split",
            build_split(&owned(&["ab", "a.{0,2}", ".*b", "seg1.*"])).unwrap(),
        ));
        out
    }

    /// Caps around every boundary: the distinct count and the largest scan.
    fn caps(segments: &[Arc<InvertedIndexReader>], automata: &TermAutomata) -> Vec<usize> {
        let (all, _) = reference::<tantivy_fst::Regex>(segments, automata, &[], usize::MAX, None);
        let distinct = all.len();
        let mut caps = vec![1, 2, distinct / 2, distinct, distinct + 1, COLLECT_CAP];
        caps.extend([distinct.saturating_sub(1), distinct / 4]);
        caps.retain(|&c| c > 0);
        caps.sort_unstable();
        caps.dedup();
        caps
    }

    fn assert_matches_reference<T>(
        label: &str,
        segments: &[Arc<InvertedIndexReader>],
        automata: &TermAutomata,
        extra: &[T],
        scope: Option<&[SegmentTermScope]>,
        caps: &[usize],
        pool: &rayon::ThreadPool,
    ) -> usize
    where
        T: tantivy_fst::Automaton + Sync,
        T::State: Clone,
    {
        let mut checked = 0;
        for &cap in caps {
            let expected = reference(segments, automata, extra, cap, scope);
            for mode in [ScanMode::Parallel, ScanMode::Inline] {
                let (actual, stats) =
                    pool.install(|| run(segments, automata, extra, cap, mode, scope));
                assert_eq!(actual, expected, "{label} cap {cap} {mode:?}");
                assert_eq!(stats.retried, expected.1, "{label} cap {cap} {mode:?}");
                if !expected.1 {
                    assert_eq!(
                        stats.scans, stats.pairs,
                        "{label}: an uncapped union scans all"
                    );
                }
                checked += 1;
            }
        }
        checked
    }

    /// Accepts what `inner` does and raises `flag` on its first match.
    struct Cancels {
        inner: tantivy_fst::Regex,
        flag: Arc<std::sync::atomic::AtomicBool>,
    }

    impl tantivy_fst::Automaton for Cancels {
        type State = Option<usize>;
        fn start(&self) -> Self::State {
            self.inner.start()
        }
        fn is_match(&self, state: &Self::State) -> bool {
            let matched = self.inner.is_match(state);
            if matched {
                self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            matched
        }
        fn can_match(&self, state: &Self::State) -> bool {
            self.inner.can_match(state)
        }
        fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
            self.inner.accept(state, byte)
        }
    }

    fn distinct_segments(count: usize, per: usize) -> Vec<Arc<InvertedIndexReader>> {
        let batches: Vec<Vec<String>> = (0..count)
            .map(|s| (0..per).map(|i| format!("t{s}_{i}")).collect())
            .collect();
        index_segments(&batches)
    }

    /// A cancellation raised inside one lane's scan fails the whole collection.
    #[test]
    fn cancellation_inside_a_scan_propagates_in_both_modes() {
        let segments = distinct_segments(32, 10);
        let all = build_uncached(&[".*".to_string()]).unwrap();
        let pool = pool(4);
        for mode in [ScanMode::Parallel, ScanMode::Inline] {
            let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let extra = [Cancels {
                inner: tantivy_fst::Regex::new("t17_.*").unwrap(),
                flag: Arc::clone(&flag),
            }];
            let result = pool.install(|| {
                collect_ranked_in_scope(
                    &segments,
                    &all,
                    &extra,
                    1_000,
                    mode,
                    None,
                    &LexicalFlag::shared(&flag),
                )
            });
            let err = result.expect_err("cancelled collection must fail");
            assert!(err.to_string().contains("cancel"), "{mode:?}: {err}");
        }
    }

    /// A flag raised before the call fails it without scanning.
    #[test]
    fn cancellation_before_the_call_propagates_in_both_modes() {
        let segments = distinct_segments(4, 10);
        let all = build_uncached(&[".*".to_string()]).unwrap();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        for mode in [ScanMode::Parallel, ScanMode::Inline] {
            let mut stats = CollectStats::default();
            let result = collect_ranked_in_scope_with_stats::<tantivy_fst::Regex>(
                &segments,
                &all,
                &[],
                1_000,
                mode,
                None,
                &LexicalFlag::shared(&flag),
                &mut stats,
            );
            assert!(result.is_err(), "{mode:?}");
            assert_eq!(stats.scans, 0, "{mode:?}");
        }
    }

    /// Huge caps drop to two lanes: the result must not depend on it.
    #[test]
    fn lane_count_does_not_change_the_result() {
        let vocabulary = vocabulary(160, 3);
        let batches = overlapping_segments(16, &vocabulary, 40, 5);
        let segments = index_segments(&batches);
        let pool = pool(8);
        for (name, automata) in queries() {
            let expected =
                reference::<tantivy_fst::Regex>(&segments, &automata, &[], usize::MAX, None);
            let (actual, stats) = pool.install(|| {
                run::<tantivy_fst::Regex>(
                    &segments,
                    &automata,
                    &[],
                    usize::MAX,
                    ScanMode::Parallel,
                    None,
                )
            });
            assert_eq!(stats.lanes, 2, "{name}");
            assert_eq!(actual, expected, "{name}");
        }
    }

    #[test]
    fn bounded_fan_in_equals_the_buffered_union_across_segment_counts() {
        let vocabulary = vocabulary(160, 7);
        let typo = [
            tantivy_fst::Regex::new("a.").unwrap(),
            tantivy_fst::Regex::new(".*c").unwrap(),
        ];
        let pool = pool(4);
        let mut checked = 0;
        for segment_count in [1, 8, 32, 128] {
            let batches =
                overlapping_segments(segment_count, &vocabulary, 40, segment_count as u64);
            let segments = index_segments(&batches);
            let scope = mixed_scope(&batches);
            for (name, automata) in queries() {
                let caps = caps(&segments, &automata);
                let label = format!("{segment_count} segments, {name}");
                checked += assert_matches_reference::<tantivy_fst::Regex>(
                    &label,
                    &segments,
                    &automata,
                    &[],
                    None,
                    &caps,
                    &pool,
                );
                // Typo-like extra automata overlap the regex branches.
                checked += assert_matches_reference(
                    &format!("{label} + extra"),
                    &segments,
                    &automata,
                    &typo,
                    None,
                    &caps,
                    &pool,
                );
                checked += assert_matches_reference::<tantivy_fst::Regex>(
                    &format!("{label} scoped"),
                    &segments,
                    &automata,
                    &[],
                    Some(&scope),
                    &caps,
                    &pool,
                );
            }
        }
        assert!(checked > 500, "only {checked} cases checked");
    }

    /// Pins a pre-existing inconsistency, deliberately preserved: the uncapped
    /// union sums a segment's doc_freq once per source accepting the term, the
    /// ordered retry once per segment. In typo mode the exact form matches both
    /// its regex branch and the edit-distance automaton, doubling its frequency.
    #[test]
    fn doc_freq_counts_each_accepting_source_in_the_uncapped_union() {
        let segments = index_segments(&[vec!["z".into(), "y".into()], vec!["z".into()]]);
        let automata = build_uncached(&["z".to_string()]).unwrap();
        let typo = [tantivy_fst::Regex::new("z").unwrap()];
        let pool = pool(2);
        for mode in [ScanMode::Parallel, ScanMode::Inline] {
            let ((terms, capped), _) =
                pool.install(|| run(&segments, &automata, &typo, 10, mode, None));
            assert!(!capped);
            // "z" is in two documents, but both sources count both segments.
            assert_eq!(
                terms,
                [RankedTerm {
                    term: "z".into(),
                    branch: 0,
                    doc_freq: 4
                }]
            );
            assert_eq!(
                (terms, capped),
                reference(&segments, &automata, &typo, 10, None)
            );
        }
        // Split DFAs whose branches both accept the term behave the same way.
        let split = build_split(&["z".to_string(), "z|y".to_string()]).unwrap();
        let ((terms, _), _) =
            run::<tantivy_fst::Regex>(&segments, &split, &[], 10, ScanMode::Inline, None);
        assert_eq!(terms[0].term, "z");
        assert_eq!(terms[0].doc_freq, 4);
        // The ordered retry (capped) counts each segment once.
        let one_letter = index_segments(&[vec!["z".into(), "z".into(), "y".into(), "x".into()]]);
        let ((terms, capped), _) = run(
            &one_letter,
            &automata,
            &[tantivy_fst::Regex::new(".").unwrap()],
            2,
            ScanMode::Inline,
            None,
        );
        assert!(capped);
        assert_eq!(terms[0].term, "z");
        assert_eq!(terms[0].doc_freq, 2);
    }

    #[test]
    fn overflow_stops_the_remaining_scans() {
        let pool = pool(4);
        // Every segment alone overflows the per-scan cap: the first scan decides.
        let vocabulary = vocabulary(200, 11);
        let batches: Vec<Vec<String>> = (0..32).map(|_| vocabulary.clone()).collect();
        let segments = index_segments(&batches);
        let broad = build_uncached(&["ab".to_string(), ".*".to_string()]).unwrap();
        let expected = reference::<tantivy_fst::Regex>(&segments, &broad, &[], 50, None);
        assert!(expected.1);
        let (actual, stats) =
            run::<tantivy_fst::Regex>(&segments, &broad, &[], 50, ScanMode::Inline, None);
        assert_eq!(actual, expected);
        assert_eq!((stats.pairs, stats.scans, stats.visited), (32, 1, 50));
        assert!(stats.retried && stats.retry_visited > 0);
        let (actual, stats) = pool.install(|| {
            run::<tantivy_fst::Regex>(&segments, &broad, &[], 50, ScanMode::Parallel, None)
        });
        assert_eq!(actual, expected);
        assert!(stats.scans <= stats.lanes, "{stats:?}");

        // Each segment fits; the union outgrows the cap at the third segment.
        let batches: Vec<Vec<String>> = (0..32)
            .map(|s| (0..10).map(|i| format!("t{s}_{i}")).collect())
            .collect();
        let segments = index_segments(&batches);
        let all = build_uncached(&[".*".to_string()]).unwrap();
        let expected = reference::<tantivy_fst::Regex>(&segments, &all, &[], 25, None);
        assert!(expected.1);
        let (actual, stats) =
            run::<tantivy_fst::Regex>(&segments, &all, &[], 25, ScanMode::Inline, None);
        assert_eq!(actual, expected);
        assert_eq!((stats.scans, stats.visited), (3, 30));
        let (actual, stats) = pool.install(|| {
            run::<tantivy_fst::Regex>(&segments, &all, &[], 25, ScanMode::Parallel, None)
        });
        assert_eq!(actual, expected);
        assert!(stats.scans < stats.pairs, "{stats:?}");

        // Without overflow every pair is scanned once and nothing is retried.
        let (actual, stats) =
            run::<tantivy_fst::Regex>(&segments, &all, &[], 320, ScanMode::Inline, None);
        assert_eq!(
            actual,
            reference::<tantivy_fst::Regex>(&segments, &all, &[], 320, None)
        );
        assert_eq!(
            (stats.scans, stats.visited, stats.retried),
            (32, 320, false)
        );
    }

    /// Live bytes of one collection, with `threads` enrolled scan workers.
    fn peak<T>(threads: usize, run: impl FnOnce() -> T + Send) -> usize
    where
        T: Send,
    {
        let pool = measured_pool(threads);
        let (_, peak) = crate::allocation_counter::peak_live_bytes(|| pool.install(|| drop(run())));
        peak
    }

    /// The buffered union held every scan's hits at once (sources × segments ×
    /// hits); the fan-in holds at most `lanes` scans besides the union itself.
    #[test]
    fn peak_memory_does_not_grow_with_the_segment_count() {
        let vocabulary = vocabulary(3_000, 23);
        let all = build_uncached(&[".*".to_string()]).unwrap();
        let mut rows = Vec::new();
        for segment_count in [8, 32, 128] {
            // The same terms in every segment: the union stays small.
            let batches: Vec<Vec<String>> =
                (0..segment_count).map(|_| vocabulary.clone()).collect();
            let segments = index_segments(&batches);
            let old = peak(4, || {
                reference::<tantivy_fst::Regex>(&segments, &all, &[], COLLECT_CAP, None)
            });
            let new_parallel = peak(4, || {
                collect_ranked_in_scope::<tantivy_fst::Regex>(
                    &segments,
                    &all,
                    &[],
                    COLLECT_CAP,
                    ScanMode::Parallel,
                    None,
                    &LexicalFlag::default(),
                )
                .unwrap()
            });
            let new_inline = peak(1, || {
                collect_ranked_in_scope::<tantivy_fst::Regex>(
                    &segments,
                    &all,
                    &[],
                    COLLECT_CAP,
                    ScanMode::Inline,
                    None,
                    &LexicalFlag::default(),
                )
                .unwrap()
            });
            eprintln!(
                "{segment_count} segments × {} terms: peak live bytes old {old}, new parallel {new_parallel}, new inline {new_inline}",
                vocabulary.len()
            );
            rows.push((old, new_parallel, new_inline));
        }
        let (old_8, parallel_8, inline_8) = rows[0];
        let (old_128, parallel_128, inline_128) = rows[2];
        assert!(
            old_128 > 10 * old_8,
            "the old peak grows with segments: {rows:?}"
        );
        assert!(parallel_128 < 2 * parallel_8, "{rows:?}");
        assert!(inline_128 < 2 * inline_8, "{rows:?}");
        assert!(parallel_128 * 10 < old_128, "{rows:?}");
    }

    /// Hebrew-like dictionary words of 2..=8 letters.
    fn words(count: usize, seed: u64) -> Vec<String> {
        const LETTERS: &[char] = &[
            'א', 'ב', 'ג', 'ד', 'ה', 'ו', 'ז', 'ח', 'ט', 'י', 'כ', 'ל', 'מ', 'נ', 'ס', 'ע', 'פ',
            'צ', 'ק', 'ר', 'ש', 'ת',
        ];
        let mut rng = Lcg(seed);
        let mut out = std::collections::BTreeSet::new();
        while out.len() < count {
            let len = 2 + rng.below(7);
            out.insert(
                (0..len)
                    .map(|_| LETTERS[rng.below(LETTERS.len())])
                    .collect::<String>(),
            );
        }
        out.into_iter().collect()
    }

    fn median(mut samples: Vec<f64>) -> f64 {
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    }

    /// Before/after on synthetic indexes (old = the buffered union above):
    /// `cargo test --release --lib measure_term_collection -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn measure_term_collection() {
        use std::time::Instant;

        const PER_SEGMENT: usize = 12_000;
        const ROUNDS: usize = 3;
        let threads = (std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).clamp(1, 8);
        let shared = words(40_000, 1);
        let distinct = words(400_000, 2);
        let all = build_uncached(&[".*".to_string()]).unwrap();
        let typo = [tantivy_fst::Regex::new(".{2,4}").unwrap()];
        let pool = pool(threads);
        eprintln!("scenario segments old_ms new_ms old_peak_bytes new_peak_bytes scans/pairs retried lanes peak_scan_bytes ({threads} threads)");
        for segment_count in [1, 8, 32, 128] {
            for scenario in ["uncapped", "typo", "overflow"] {
                let vocabulary = if scenario == "overflow" {
                    &distinct
                } else {
                    &shared
                };
                let mut rng = Lcg(segment_count as u64);
                let batches: Vec<Vec<String>> = (0..segment_count)
                    .map(|_| {
                        (0..PER_SEGMENT)
                            .map(|_| vocabulary[rng.below(vocabulary.len())].clone())
                            .collect()
                    })
                    .collect();
                let segments = index_segments(&batches);
                drop(batches);
                let extra: &[tantivy_fst::Regex] = if scenario == "typo" { &typo } else { &[] };
                let old = || {
                    reference_in_mode(
                        &segments,
                        &all,
                        extra,
                        COLLECT_CAP,
                        ScanMode::Parallel,
                        None,
                    )
                };
                let new = || {
                    run(
                        &segments,
                        &all,
                        extra,
                        COLLECT_CAP,
                        ScanMode::Parallel,
                        None,
                    )
                };
                let (expected, (actual, stats)) = pool.install(|| (old(), new()));
                assert_eq!(actual, expected, "{scenario} {segment_count}");
                let (mut old_ms, mut new_ms) = (Vec::new(), Vec::new());
                for round in 0..ROUNDS * 2 {
                    // ABBA order.
                    let old_first = round % 4 == 0 || round % 4 == 3;
                    for is_old in [old_first, !old_first] {
                        let start = Instant::now();
                        if is_old {
                            drop(pool.install(old));
                        } else {
                            drop(pool.install(new));
                        }
                        let ms = start.elapsed().as_secs_f64() * 1e3;
                        if is_old {
                            old_ms.push(ms)
                        } else {
                            new_ms.push(ms)
                        }
                    }
                }
                let old_peak = peak(threads, old);
                let new_peak = peak(threads, new);
                eprintln!(
                    "{scenario} {segment_count} {:.1} {:.1} {old_peak} {new_peak} {}/{} {} {} {}",
                    median(old_ms),
                    median(new_ms),
                    stats.scans,
                    stats.pairs,
                    stats.retried,
                    stats.lanes,
                    stats.peak_scan_bytes,
                );
            }
        }
    }
}
