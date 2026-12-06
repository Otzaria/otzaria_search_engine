use crate::api::search_engine::BookLineRange;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use tantivy::columnar::{Column, StrColumn};
use tantivy::query::{
    EmptyScorer, EnableScoring, Explanation, Query, Scorer, TermSetQuery, Weight,
};
use tantivy::schema::Field;
use tantivy::{DocId, DocSet, Score, SegmentReader, Term, TERMINATED};

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct LineRanges(BTreeMap<String, Vec<Range<u64>>>);

impl LineRanges {
    pub(crate) fn new(ranges: &[BookLineRange]) -> anyhow::Result<Arc<Self>> {
        let mut books = BTreeMap::<String, Vec<Range<u64>>>::new();
        for range in ranges {
            anyhow::ensure!(
                !range.file_path.is_empty(),
                "a line range needs a book identity"
            );
            let end = range.end.map(u64::from).unwrap_or(u64::from(u32::MAX) + 1);
            anyhow::ensure!(
                u64::from(range.start) < end,
                "a line range must not be empty or reversed"
            );
            books
                .entry(range.file_path.clone())
                .or_default()
                .push(u64::from(range.start)..end);
        }
        for ranges in books.values_mut() {
            ranges.sort_unstable_by_key(|range| (range.start, range.end));
            let mut merged = Vec::<Range<u64>>::new();
            for range in ranges.drain(..) {
                if let Some(last) = merged.last_mut().filter(|last| last.end >= range.start) {
                    last.end = last.end.max(range.end);
                } else {
                    merged.push(range);
                }
            }
            *ranges = merged;
        }
        Ok(Arc::new(Self(books)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Retained range payloads; shared by the plan key and its query wrappers.
    pub(crate) fn payload_bytes(&self) -> usize {
        self.0
            .iter()
            .map(|(book, ranges)| {
                std::mem::size_of::<(String, Vec<Range<u64>>)>()
                    + book.capacity()
                    + ranges.capacity() * std::mem::size_of::<Range<u64>>()
            })
            .sum()
    }

    #[cfg(feature = "semantic-integration")]
    pub(crate) fn sidecar_ranges(
        &self,
    ) -> Option<Vec<otzaria_semantic_search::semantic::types::BookLineRange>> {
        if self.is_empty() {
            return None;
        }
        Some(
            self.0
                .iter()
                .flat_map(|(book, ranges)| {
                    ranges.iter().map(|range| {
                        otzaria_semantic_search::semantic::types::BookLineRange {
                            file_path: book.clone(),
                            start: range.start as u32,
                            end: u32::try_from(range.end).ok(),
                        }
                    })
                })
                .collect(),
        )
    }

    pub(crate) fn apply(self: &Arc<Self>, inner: Box<dyn Query>) -> Box<dyn Query> {
        if self.is_empty() {
            inner
        } else {
            Box::new(LineRangeQuery {
                inner,
                ranges: Arc::clone(self),
                as_all: false,
            })
        }
    }

    /// The ranges over every document: seeded from the books' `filePath` postings instead of
    /// walking all documents, with the same constant score and cost as `AllQuery`.
    pub(crate) fn apply_to_all(self: &Arc<Self>, file_path: Field) -> Box<dyn Query> {
        let books = self
            .0
            .keys()
            .map(|book| Term::from_field_text(file_path, book));
        Box::new(LineRangeQuery {
            inner: Box::new(TermSetQuery::new(books)),
            ranges: Arc::clone(self),
            as_all: true,
        })
    }

    pub(crate) fn columns(&self, reader: &SegmentReader) -> tantivy::Result<RangeColumns> {
        let paths = reader.fast_fields().str("filePath")?;
        let mut by_ord = BTreeMap::new();
        if let Some(paths) = &paths {
            for (path, ranges) in &self.0 {
                if let Some(ord) = paths.dictionary().term_ord(path.as_bytes())? {
                    by_ord.insert(ord, ranges.clone());
                }
            }
        }
        Ok(RangeColumns {
            paths,
            id: reader.fast_fields().u64("id")?,
            by_ord,
        })
    }
}

pub(crate) struct RangeColumns {
    paths: Option<StrColumn>,
    id: Column<u64>,
    by_ord: BTreeMap<u64, Vec<Range<u64>>>,
}

impl RangeColumns {
    pub(crate) fn contains(&self, doc: DocId) -> bool {
        let Some(ordinal) = self.id.first(doc).and_then(|id| (id as u32).checked_sub(1)) else {
            return false;
        };
        self.paths.as_ref().is_some_and(|paths| {
            paths.term_ords(doc).any(|ord| {
                self.by_ord.get(&ord).is_some_and(|ranges| {
                    let ordinal = u64::from(ordinal);
                    let index = ranges.partition_point(|range| range.end <= ordinal);
                    ranges
                        .get(index)
                        .is_some_and(|range| range.contains(&ordinal))
                })
            })
        })
    }
}

#[derive(Debug)]
struct LineRangeQuery {
    inner: Box<dyn Query>,
    ranges: Arc<LineRanges>,
    // Stands in for `AllQuery`: report its cost so intersections sum scores in the same order.
    as_all: bool,
}

impl Clone for LineRangeQuery {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.box_clone(),
            ranges: Arc::clone(&self.ranges),
            as_all: self.as_all,
        }
    }
}

impl Query for LineRangeQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(LineRangeWeight {
            inner: self.inner.weight(scoring)?,
            ranges: Arc::clone(&self.ranges),
            as_all: self.as_all,
        }))
    }
}

struct LineRangeWeight {
    inner: Box<dyn Weight>,
    ranges: Arc<LineRanges>,
    as_all: bool,
}

impl Weight for LineRangeWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let columns = self.ranges.columns(reader)?;
        // No range book in this segment: nothing can match, so skip walking it.
        if columns.by_ord.is_empty() {
            return Ok(Box::new(EmptyScorer));
        }
        let mut scorer = LineRangeScorer {
            inner: self.inner.scorer(reader, boost)?,
            columns,
            size_hint: self.as_all.then(|| reader.max_doc()),
            #[cfg(test)]
            probes: 0,
        };
        scorer.skip_excluded();
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        if !self.ranges.columns(reader)?.contains(doc) {
            return Err(tantivy::TantivyError::InvalidArgument(
                "document is outside the selected line ranges".into(),
            ));
        }
        self.inner.explain(reader, doc)
    }
}

struct LineRangeScorer {
    inner: Box<dyn Scorer>,
    columns: RangeColumns,
    size_hint: Option<u32>,
    #[cfg(test)]
    probes: u64,
}

impl LineRangeScorer {
    fn skip_excluded(&mut self) -> DocId {
        let mut doc = self.inner.doc();
        while doc != TERMINATED && !self.probe(doc) {
            doc = self.inner.advance();
        }
        doc
    }

    fn probe(&mut self, doc: DocId) -> bool {
        #[cfg(test)]
        {
            self.probes += 1;
        }
        self.columns.contains(doc)
    }
}

impl DocSet for LineRangeScorer {
    fn advance(&mut self) -> DocId {
        self.inner.advance();
        self.skip_excluded()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.inner.doc() < target {
            self.inner.seek(target);
        }
        self.skip_excluded()
    }

    fn doc(&self) -> DocId {
        self.inner.doc()
    }
    fn size_hint(&self) -> u32 {
        self.size_hint.unwrap_or_else(|| self.inner.size_hint())
    }
}

impl Scorer for LineRangeScorer {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::collector::TopDocs;
    use tantivy::query::{AllQuery, BooleanQuery, Occur, TermQuery};
    use tantivy::schema::{IndexRecordOption, Schema, FAST, STRING, TEXT};
    use tantivy::{doc, Index, Searcher};

    struct Fixture {
        searcher: Searcher,
        path: Field,
        text: Field,
    }

    /// Three segments: book `a` with 50 lines, book `b` alone, then `a` and `b` mixed.
    fn fixture() -> Fixture {
        let mut builder = Schema::builder();
        let path = builder.add_text_field("filePath", STRING | FAST);
        let id = builder.add_u64_field("id", FAST);
        let text = builder.add_text_field("text", TEXT);
        let index = Index::create_in_ram(builder.build());
        let mut writer: tantivy::IndexWriter = index.writer(15_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
        let segments: [&[(&str, u64)]; 3] = [&[("a", 50)], &[("b", 400)], &[("b", 300), ("a", 20)]];
        for books in segments {
            for &(book, lines) in books {
                let base = if book == "a" { 1u64 << 32 } else { 2u64 << 32 };
                for line in 0..lines {
                    let words = if line % 3 == 0 { "x y y z" } else { "x z" };
                    writer
                        .add_document(doc!(path => book, id => base + line + 1, text => words))
                        .unwrap();
                }
            }
            writer.commit().unwrap();
        }
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 3);
        Fixture {
            searcher,
            path,
            text,
        }
    }

    fn docs_and_probes(weight: &dyn Weight, reader: &SegmentReader) -> (Vec<DocId>, u64) {
        let mut scorer = weight.scorer(reader, 1.0).unwrap();
        let mut docs = Vec::new();
        while scorer.doc() != TERMINATED {
            docs.push(scorer.doc());
            scorer.advance();
        }
        let probes = scorer
            .downcast_ref::<LineRangeScorer>()
            .map_or(0, |scorer| scorer.probes);
        (docs, probes)
    }

    #[test]
    fn range_filter_skips_segments_without_the_book_and_seeds_from_its_postings() {
        let f = fixture();
        let ranges = LineRanges::new(&[BookLineRange {
            file_path: "a".into(),
            start: 10,
            end: None,
        }])
        .unwrap();
        let scoring = EnableScoring::enabled_from_searcher(&f.searcher);
        let walked = ranges.apply(Box::new(AllQuery)).weight(scoring).unwrap();
        let seeded = ranges.apply_to_all(f.path).weight(scoring).unwrap();
        let mut before = Vec::new();
        let mut after = Vec::new();
        for reader in f.searcher.segment_readers() {
            let (walked_docs, walked_probes) = docs_and_probes(walked.as_ref(), reader);
            let (seeded_docs, seeded_probes) = docs_and_probes(seeded.as_ref(), reader);
            assert_eq!(walked_docs, seeded_docs);
            before.push((reader.max_doc(), walked_probes));
            after.push((reader.max_doc(), seeded_probes));
        }
        before.sort_unstable();
        after.sort_unstable();
        // Only `a`'s documents are probed, and the segment holding only `b` is never walked.
        assert_eq!(after, [(50, 50), (320, 20), (400, 0)]);
        assert_eq!(before, [(50, 50), (320, 320), (400, 0)]);
        let all = ranges.apply(Box::new(AllQuery));
        let hits = f.searcher.search(&all, &tantivy::collector::Count).unwrap();
        assert_eq!(hits, 40 + 10);
    }

    #[test]
    fn seeded_range_filter_keeps_scores_and_their_summation_order() {
        let f = fixture();
        let ranges = LineRanges::new(&[
            BookLineRange {
                file_path: "a".into(),
                start: 0,
                end: None,
            },
            BookLineRange {
                file_path: "b".into(),
                start: 5,
                end: Some(290),
            },
        ])
        .unwrap();
        let term = |word: &str| -> Box<dyn Query> {
            Box::new(TermQuery::new(
                Term::from_field_text(f.text, word),
                IndexRecordOption::WithFreqs,
            ))
        };
        let search = |filter: Box<dyn Query>| {
            let query = BooleanQuery::new(vec![
                (Occur::Must, term("y")),
                (Occur::Must, term("z")),
                (Occur::Must, filter),
            ]);
            f.searcher
                .search(&query, &TopDocs::with_limit(10_000).order_by_score())
                .unwrap()
                .into_iter()
                .map(|(score, address)| (score.to_bits(), address))
                .collect::<Vec<_>>()
        };
        let walked = search(ranges.apply(Box::new(AllQuery)));
        assert!(walked.len() > 100);
        assert_eq!(walked, search(ranges.apply_to_all(f.path)));
        let scoring = EnableScoring::enabled_from_searcher(&f.searcher);
        let seeded = ranges.apply_to_all(f.path).weight(scoring).unwrap();
        for reader in f.searcher.segment_readers() {
            let scorer = seeded.scorer(reader, 1.0).unwrap();
            assert_eq!(scorer.cost(), u64::from(reader.max_doc()));
        }
    }

    #[test]
    fn ranges_have_a_canonical_cache_key_and_preserve_source_identity() {
        let ranges = vec![
            BookLineRange {
                file_path: "id:7".into(),
                start: 2,
                end: Some(4),
            },
            BookLineRange {
                file_path: "id:7".into(),
                start: 4,
                end: None,
            },
            BookLineRange {
                file_path: "uid:7".into(),
                start: 1,
                end: Some(2),
            },
        ];
        let expected = LineRanges::new(&ranges).unwrap();
        let reversed: Vec<_> = ranges.into_iter().rev().collect();
        assert_eq!(expected, LineRanges::new(&reversed).unwrap());
        assert_eq!(expected.0["id:7"], vec![2..u64::from(u32::MAX) + 1]);
        assert_eq!(expected.0["uid:7"], vec![1..2]);
        assert!(LineRanges::new(&[]).unwrap().is_empty());
    }

    #[test]
    fn invalid_ranges_are_rejected_before_search() {
        for range in [
            BookLineRange {
                file_path: "".into(),
                start: 0,
                end: None,
            },
            BookLineRange {
                file_path: "id:7".into(),
                start: 4,
                end: Some(4),
            },
            BookLineRange {
                file_path: "id:7".into(),
                start: 4,
                end: Some(2),
            },
        ] {
            assert!(LineRanges::new(&[range]).is_err());
        }
    }
}
