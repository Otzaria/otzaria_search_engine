use crate::api::search_engine::BookLineRange;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use tantivy::columnar::{Column, StrColumn};
use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};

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
            })
        }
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
}

impl Clone for LineRangeQuery {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.box_clone(),
            ranges: Arc::clone(&self.ranges),
        }
    }
}

impl Query for LineRangeQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(LineRangeWeight {
            inner: self.inner.weight(scoring)?,
            ranges: Arc::clone(&self.ranges),
        }))
    }
}

struct LineRangeWeight {
    inner: Box<dyn Weight>,
    ranges: Arc<LineRanges>,
}

impl Weight for LineRangeWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut scorer = LineRangeScorer {
            inner: self.inner.scorer(reader, boost)?,
            columns: self.ranges.columns(reader)?,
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
}

impl LineRangeScorer {
    fn skip_excluded(&mut self) -> DocId {
        let mut doc = self.inner.doc();
        while doc != TERMINATED && !self.columns.contains(doc) {
            doc = self.inner.advance();
        }
        doc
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
        self.inner.size_hint()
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
