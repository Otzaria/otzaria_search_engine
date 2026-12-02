//! Release comparison harness for bounded regex-phrase posting unions.
//!
//! OTZARIA_PHRASE_INDEX=/path/to/index cargo run --release --example phrase_query_performance
//! OTZARIA_PHRASE_SYNTHETIC=1 adds sparse/dense 1/2/4/8/9/32-alternative cases.
//! OTZARIA_PHRASE_PROFILE=1 runs the first real query for ten seconds for sampling.
//! Compare identical harness builds against the old and new Tantivy revisions.
//! First-call latency is reported separately; no operating-system caches are cleared.
use std::sync::Arc;
use std::time::{Duration, Instant};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::RegexPhraseQuery;
use tantivy::schema::{Schema, TEXT};
use tantivy::{DocAddress, Index, IndexReader, Score, Searcher, TantivyDocument};
use tantivy_fst::Automaton;

#[derive(Clone, Debug)]
struct WordAutomaton {
    bytes: Vec<u8>,
    prefix: bool,
}
impl Automaton for WordAutomaton {
    type State = usize;
    fn start(&self) -> usize {
        0
    }
    fn is_match(&self, state: &usize) -> bool {
        *state == self.bytes.len()
    }
    fn can_match(&self, state: &usize) -> bool {
        *state != usize::MAX
    }
    fn accept(&self, state: &usize, byte: u8) -> usize {
        if *state == usize::MAX {
            return usize::MAX;
        }
        if (!self.prefix && matches!(byte, b'\'' | b'"'))
            || (self.prefix && *state == self.bytes.len())
        {
            return *state;
        }
        if self.bytes.get(*state) == Some(&byte) {
            state + 1
        } else {
            usize::MAX
        }
    }
}

fn query(
    searcher: &Searcher,
    words: &[&str],
    prefix: bool,
) -> tantivy::Result<RegexPhraseQuery<WordAutomaton>> {
    let field = searcher.schema().get_field("text")?;
    let mut query = RegexPhraseQuery::from_automata(
        field,
        words
            .iter()
            .enumerate()
            .map(|(i, word)| {
                (
                    i,
                    if prefix {
                        format!("{word}.*")
                    } else {
                        (*word).to_string()
                    },
                    Arc::new(WordAutomaton {
                        bytes: word.as_bytes().to_vec(),
                        prefix: prefix,
                    }),
                )
            })
            .collect(),
        0,
    );
    query.set_max_expansions(256);
    Ok(query)
}

fn checksum(hits: &[(Score, DocAddress)]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for (score, address) in hits {
        for part in [score.to_bits(), address.segment_ord, address.doc_id] {
            hash = (hash ^ u64::from(part)).wrapping_mul(0x100000001b3);
        }
    }
    hash
}

fn measure(
    searcher: &Searcher,
    dataset: &str,
    phrase: &str,
    alternatives: usize,
    prefix: bool,
) -> tantivy::Result<()> {
    let words: Vec<_> = phrase.split_whitespace().collect();
    let query = query(searcher, &words, prefix)?;
    let collector = TopDocs::with_limit(100).order_by_score();
    let start = Instant::now();
    let count = searcher.search(&query, &Count)?;
    let first_count_us = start.elapsed().as_micros();
    let start = Instant::now();
    let hits = searcher.search(&query, &collector)?;
    let first_top_us = start.elapsed().as_micros();
    let expected_hash = checksum(&hits);
    if std::env::var_os("OTZARIA_PHRASE_PROFILE").is_some() {
        eprintln!("PROFILE_READY dataset={dataset} phrase={phrase:?} count={count}");
        let start = Instant::now();
        let mut iterations = 0;
        while start.elapsed() < Duration::from_secs(10) {
            assert_eq!(searcher.search(&query, &Count)?, count);
            iterations += 1;
        }
        eprintln!(
            "PROFILE_DONE iterations={iterations} elapsed_us={}",
            start.elapsed().as_micros()
        );
        return Ok(());
    }
    let (mut count_ns, mut top_ns) = (Vec::new(), Vec::new());
    for iteration in 0..24 {
        // Alternate collectors to avoid always measuring the same cache order.
        for top in if iteration % 2 == 0 {
            [false, true]
        } else {
            [true, false]
        } {
            let start = Instant::now();
            if top {
                assert_eq!(
                    checksum(&searcher.search(&query, &collector)?),
                    expected_hash
                );
            } else {
                assert_eq!(searcher.search(&query, &Count)?, count);
            }
            let ns = start.elapsed().as_nanos();
            if iteration >= 4 {
                if top {
                    top_ns.push(ns);
                } else {
                    count_ns.push(ns);
                }
            }
        }
    }
    count_ns.sort_unstable();
    top_ns.sort_unstable();
    println!("{{\"dataset\":{dataset:?},\"phrase\":{phrase:?},\"alternatives\":{alternatives},\"docs\":{},\"segments\":{},\"count\":{count},\"top_hash\":\"{expected_hash:016x}\",\"first_count_us\":{first_count_us},\"first_top_us\":{first_top_us},\"count_us\":{},\"top_us\":{}}}", searcher.num_docs(), searcher.segment_readers().len(), count_ns[10]/1000, top_ns[10]/1000);
    Ok(())
}

fn synthetic(alternatives: usize, shape: &str) -> tantivy::Result<Index> {
    let mut schema = Schema::builder();
    let field = schema.add_text_field("text", TEXT);
    let index = Index::create_in_ram(schema.build());
    let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, 50_000_000)?;
    for i in 0..20_000 {
        let text = if shape == "dense" {
            (0..alternatives)
                .map(|a| format!("a{a} b{a} "))
                .collect::<String>()
        } else if shape == "uniform" {
            let a = i % alternatives;
            if i % 2 == 0 {
                format!("a{a} b0")
            } else {
                format!("a{a} x")
            }
        } else {
            let a = if alternatives > 1 && i % 10 == 9 {
                1 + (i / 10) % (alternatives - 1)
            } else {
                0
            };
            if i % 2 == 0 {
                format!("a{a} b{a}")
            } else {
                format!("b{a} a{a}")
            }
        };
        let mut doc = TantivyDocument::default();
        doc.add_text(field, &text);
        writer.add_document(doc)?;
    }
    writer.commit()?;
    writer.wait_merging_threads()?;
    Ok(index)
}

fn main() -> tantivy::Result<()> {
    let path = std::env::var_os("OTZARIA_PHRASE_INDEX");
    if let Some(path) = &path {
        let index = Index::open_in_dir(path)?;
        let reader: IndexReader = index.reader()?;
        let searcher = reader.searcher();
        for phrase in [
            "על מנת שלא",
            "על מנת",
            "אמר רב",
            "תנו רבנן",
            "אמן אמן",
            "רבנו משה בן מימון",
        ] {
            measure(&searcher, "real", phrase, 0, false)?;
            if std::env::var_os("OTZARIA_PHRASE_PROFILE").is_some() {
                return Ok(());
            }
        }
    }
    if path.is_none() || std::env::var_os("OTZARIA_PHRASE_SYNTHETIC").is_some() {
        for alternatives in [1, 2, 4, 5, 8, 9, 32] {
            for shape in ["sparse", "dense", "uniform"] {
                let index = synthetic(alternatives, shape)?;
                let reader: IndexReader = index.reader()?;
                measure(&reader.searcher(), shape, "a b", alternatives, true)?;
            }
        }
    }
    Ok(())
}
