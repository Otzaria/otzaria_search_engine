//! "Same section" scope support for advanced searches.
//!
//! An index document is a single book line, so "all words in the same
//! paragraph" is just a boolean AND — but "all words under the same heading"
//! spans documents. Every document carries a `sectionId` fast-field value
//! (identical for all lines of one heading block, globally unique across
//! books), and the engine answers the section scope in two passes:
//!
//! 1. For each query word, collect the set of `sectionId` values its
//!    documents cover ([`SectionIdsCollector`]) and intersect the sets —
//!    the sections that contain *every* word.
//! 2. Run the union of the per-word queries wrapped in
//!    [`SectionFilteredQuery`], which admits only documents whose
//!    `sectionId` is in the intersection — so the results are exactly the
//!    lines that carry a query word inside a fully-matching section.
//!
//! The intersection is computed against the same reader generation the
//! wrapped query runs on, and a section id never collides across books
//! (the id embeds the book's number), so a section from a
//! facet-excluded book can never admit lines of another book.
//!
//! Like `gap_phrase`, the wrapper is a plain `Query`/`Weight`/`Scorer`
//! sandwich, so counting, per-book counting, facet counting and boolean
//! composition all see the filtered doc set with no special-casing.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::Arc;

use crate::derived_columns::SectionIdColumn;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentOrdinal, SegmentReader, TERMINATED};

/// Distinct section ids, sorted ascending.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SectionSet(Vec<u64>);

impl SectionSet {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<u64>()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn as_slice(&self) -> &[u64] {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, section: u64) -> bool {
        self.0.binary_search(&section).is_ok()
    }

    /// `contains`, starting from `*at` (any index): ids met in ascending order cost
    /// O(1) amortized. Leaves `*at` at the first id not below `section`.
    fn contains_from(&self, at: &mut usize, section: u64) -> bool {
        let set = &self.0;
        let mut i = (*at).min(set.len());
        if i < set.len() && set[i] < section {
            // Gallop forward: the answer lies past `i`.
            let mut step = 1;
            while i + step < set.len() && set[i + step] < section {
                step *= 2;
            }
            let lo = i + step / 2 + 1;
            let hi = (i + step).min(set.len());
            i = lo + set[lo..hi].partition_point(|&s| s < section);
        } else if i > 0 && set[i - 1] >= section {
            i = set[..i].partition_point(|&s| s < section);
        }
        *at = i;
        i < set.len() && set[i] == section
    }

    /// Strictly-ascending union of sorted parts.
    fn merge(parts: Vec<SectionSet>) -> SectionSet {
        let mut parts: Vec<Vec<u64>> = parts
            .into_iter()
            .map(|part| part.0)
            .filter(|part| !part.is_empty())
            .collect();
        if parts.len() <= 1 {
            return SectionSet(parts.pop().unwrap_or_default());
        }
        let mut out = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        let mut next = vec![1usize; parts.len()];
        let mut heap: BinaryHeap<Reverse<(u64, usize)>> = parts
            .iter()
            .enumerate()
            .map(|(part, ids)| Reverse((ids[0], part)))
            .collect();
        while let Some(Reverse((section, part))) = heap.pop() {
            if out.last() != Some(&section) {
                out.push(section);
            }
            if let Some(&following) = parts[part].get(next[part]) {
                next[part] += 1;
                heap.push(Reverse((following, part)));
            }
        }
        SectionSet(out)
    }
}

impl FromIterator<u64> for SectionSet {
    fn from_iter<I: IntoIterator<Item = u64>>(ids: I) -> Self {
        let mut ids: Vec<u64> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        Self(ids)
    }
}

/// The sections that hold at least `min_required` of `order.len()` words. `order`
/// lists the words rarest first; `collect(word, allowed)` returns a word's sections,
/// limited to `allowed` when given. A section first met too late to reach the
/// threshold is never collected, and one that can no longer reach it is dropped, so
/// the state stays within the rarest words' sections. Past `budget` live sections,
/// new ones are dropped and the result is flagged truncated; within it, it is exact.
pub(crate) fn sections_reaching(
    order: &[usize],
    min_required: usize,
    budget: usize,
    mut collect: impl FnMut(usize, Option<Arc<SectionSet>>) -> anyhow::Result<SectionSet>,
) -> anyhow::Result<(SectionSet, bool)> {
    let n = order.len();
    debug_assert!((1..=n).contains(&min_required));
    // (section, words seen so far), ascending by section.
    let mut counts: Vec<(u64, u32)> = Vec::new();
    let mut truncated = false;
    for (k, &word) in order.iter().enumerate() {
        // A section first met at `k` reaches at most `n - k` words.
        let admit_new = n - k >= min_required;
        let allowed = (!admit_new).then(|| {
            Arc::new(SectionSet(
                counts
                    .iter()
                    .filter(|&&(_, seen)| seen as usize + (n - k) >= min_required)
                    .map(|&(section, _)| section)
                    .collect(),
            ))
        });
        if allowed.as_ref().is_some_and(|allowed| allowed.is_empty()) {
            return Ok((SectionSet::default(), truncated));
        }
        let sections = collect(word, allowed)?;
        #[cfg(test)]
        stats::record(counts.len() + sections.len());
        let left = n - k - 1;
        let keep = |seen: u32| seen as usize + left >= min_required;
        let (merged, dropped) = merge_counts(&counts, sections.as_slice(), admit_new, keep, budget);
        counts = merged;
        truncated |= dropped;
        // Nothing left, and no later word may bring a new section.
        if counts.is_empty() && left < min_required {
            return Ok((SectionSet::default(), truncated));
        }
    }
    Ok((
        SectionSet(counts.into_iter().map(|(section, _)| section).collect()),
        truncated,
    ))
}

/// `counts` with one more word's `sections` counted, keeping only entries `keep`
/// accepts; new sections join while the result stays within `budget`.
fn merge_counts(
    counts: &[(u64, u32)],
    sections: &[u64],
    admit_new: bool,
    keep: impl Fn(u32) -> bool,
    budget: usize,
) -> (Vec<(u64, u32)>, bool) {
    // Each step yields a section, its old count (None when new) and whether the word has it.
    fn walk<'a>(
        counts: &'a [(u64, u32)],
        sections: &'a [u64],
    ) -> impl Iterator<Item = (u64, Option<u32>, bool)> + 'a {
        let (mut i, mut j) = (0, 0);
        std::iter::from_fn(move || {
            let old = counts.get(i).copied();
            let new = sections.get(j).copied();
            Some(match (old, new) {
                (Some((s, c)), Some(t)) if s == t => {
                    i += 1;
                    j += 1;
                    (s, Some(c), true)
                }
                (Some((s, c)), Some(t)) if s < t => {
                    i += 1;
                    (s, Some(c), false)
                }
                (Some((s, c)), None) => {
                    i += 1;
                    (s, Some(c), false)
                }
                (_, Some(t)) => {
                    j += 1;
                    (t, None, true)
                }
                (None, None) => return None,
            })
        })
    }
    let admit_new = admit_new && keep(1);
    let (mut survivors, mut fresh) = (0usize, 0usize);
    for (_, old, has) in walk(counts, sections) {
        match old {
            Some(seen) => survivors += usize::from(keep(seen + u32::from(has))),
            None => fresh += usize::from(admit_new),
        }
    }
    let mut room = budget.saturating_sub(survivors);
    let truncated = fresh > room;
    let mut out = Vec::with_capacity(survivors + fresh.min(room));
    for (section, old, has) in walk(counts, sections) {
        match old {
            Some(seen) => {
                let seen = seen + u32::from(has);
                if keep(seen) {
                    out.push((section, seen));
                }
            }
            None if admit_new && room > 0 => {
                room -= 1;
                out.push((section, 1));
            }
            None => {}
        }
    }
    (out, truncated)
}

/// Test-only record of the section pre-pass on this thread.
#[cfg(test)]
pub(crate) mod stats {
    use std::cell::Cell;

    thread_local! {
        static SCANS: Cell<usize> = const { Cell::new(0) };
        static PEAK: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record(held: usize) {
        SCANS.with(|scans| scans.set(scans.get() + 1));
        PEAK.with(|peak| peak.set(peak.get().max(held)));
    }

    /// Word scans so far, and the most section entries held at once.
    pub(crate) fn take() -> (usize, usize) {
        (SCANS.with(|s| s.replace(0)), PEAK.with(|p| p.replace(0)))
    }
}

/// Collects the distinct `sectionId` values of every matching document, limited
/// to `allowed` when given.
#[derive(Default)]
pub(crate) struct SectionIdsCollector {
    allowed: Option<Arc<SectionSet>>,
}

impl SectionIdsCollector {
    pub(crate) fn within(allowed: Arc<SectionSet>) -> Self {
        Self {
            allowed: Some(allowed),
        }
    }
}

pub(crate) struct SectionIdsSegmentCollector {
    column: SectionIdColumn,
    sections: SectionRuns,
}

/// One segment's sections, as its documents arrive in order.
struct SectionRuns {
    allowed: Option<Arc<SectionSet>>,
    at: usize,
    // A section's lines are consecutive documents: one push per run, not per doc.
    last: Option<u64>,
    sections: Vec<u64>,
}

impl SectionRuns {
    fn new(allowed: Option<Arc<SectionSet>>) -> Self {
        Self {
            allowed,
            at: 0,
            last: None,
            sections: Vec::new(),
        }
    }

    fn add(&mut self, section: u64) {
        if self.last == Some(section) {
            return;
        }
        self.last = Some(section);
        if self
            .allowed
            .as_ref()
            .is_none_or(|allowed| allowed.contains_from(&mut self.at, section))
        {
            self.sections.push(section);
        }
    }

    fn finish(mut self) -> SectionSet {
        self.sections.sort_unstable();
        self.sections.dedup();
        SectionSet(self.sections)
    }
}

impl Collector for SectionIdsCollector {
    type Fruit = SectionSet;
    type Child = SectionIdsSegmentCollector;

    fn for_segment(
        &self,
        _seg_ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<SectionIdsSegmentCollector> {
        Ok(SectionIdsSegmentCollector {
            column: SectionIdColumn::open(reader)?,
            sections: SectionRuns::new(self.allowed.clone()),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, per_segment: Vec<SectionSet>) -> tantivy::Result<SectionSet> {
        Ok(SectionSet::merge(per_segment))
    }
}

impl SegmentCollector for SectionIdsSegmentCollector {
    type Fruit = SectionSet;

    fn collect(&mut self, doc: DocId, _score: Score) {
        if let Some(section) = self.column.first(doc) {
            self.sections.add(section);
        }
    }

    fn harvest(self) -> SectionSet {
        self.sections.finish()
    }
}

/// Wraps a query and admits only documents whose `sectionId` fast-field
/// value is in `allowed`. See the module docs.
pub(crate) struct SectionFilteredQuery {
    inner: Box<dyn Query>,
    allowed: Arc<SectionSet>,
    digest: u128,
}

// The page cache keys a search by this text: a digest of the set, not every id.
impl std::fmt::Debug for SectionFilteredQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SectionFilteredQuery")
            .field("inner", &self.inner)
            .field("allowed_len", &self.allowed.len())
            .field("allowed_digest", &format_args!("{:032x}", self.digest))
            .finish()
    }
}

// `Query` requires `Clone`, but `Box<dyn Query>` only clones via `box_clone`.
impl Clone for SectionFilteredQuery {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.box_clone(),
            allowed: self.allowed.clone(),
            digest: self.digest,
        }
    }
}

impl SectionFilteredQuery {
    pub(crate) fn new(inner: Box<dyn Query>, allowed: Arc<SectionSet>) -> Self {
        // The set is sorted, so hashing it in order is canonical.
        let (mut low, mut high) = (DefaultHasher::new(), DefaultHasher::new());
        high.write_u8(0x5C);
        for &section in allowed.as_slice() {
            low.write_u64(section);
            high.write_u64(section);
        }
        let digest = (u128::from(high.finish()) << 64) | u128::from(low.finish());
        Self {
            inner,
            allowed,
            digest,
        }
    }
}

impl Query for SectionFilteredQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(SectionFilteredWeight {
            inner: self.inner.weight(enable_scoring)?,
            allowed: self.allowed.clone(),
        }))
    }
}

struct SectionFilteredWeight {
    inner: Box<dyn Weight>,
    allowed: Arc<SectionSet>,
}

impl Weight for SectionFilteredWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        if self.allowed.is_empty() {
            return Ok(Box::new(EmptyScorer));
        }
        let inner = self.inner.scorer(reader, boost)?;
        let column = SectionIdColumn::open(reader)?;
        Ok(Box::new(SectionFilteredScorer::new(
            inner,
            column,
            self.allowed.clone(),
        )))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }
}

struct SectionFilteredScorer {
    inner: Box<dyn Scorer>,
    column: SectionIdColumn,
    allowed: Arc<SectionSet>,
    at: usize,
    // Consecutive docs mostly share a section: reuse its answer.
    last: Option<(u64, bool)>,
}

impl SectionFilteredScorer {
    fn new(inner: Box<dyn Scorer>, column: SectionIdColumn, allowed: Arc<SectionSet>) -> Self {
        let mut scorer = Self {
            inner,
            column,
            allowed,
            at: 0,
            last: None,
        };
        // A freshly built DocSet must already sit on its first matching doc.
        let mut doc = scorer.inner.doc();
        while doc != TERMINATED && !scorer.admitted(doc) {
            doc = scorer.inner.advance();
        }
        scorer
    }

    fn admitted(&mut self, doc: DocId) -> bool {
        let Some(section) = self.column.first(doc) else {
            return false;
        };
        if let Some((last, admitted)) = self.last {
            if last == section {
                return admitted;
            }
        }
        let admitted = self.allowed.contains_from(&mut self.at, section);
        self.last = Some((section, admitted));
        admitted
    }
}

impl DocSet for SectionFilteredScorer {
    fn advance(&mut self) -> DocId {
        loop {
            let doc = self.inner.advance();
            if doc == TERMINATED || self.admitted(doc) {
                return doc;
            }
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        // Already positioned on an admitted doc at or past the target.
        if self.inner.doc() >= target {
            return self.inner.doc();
        }
        let mut doc = self.inner.seek(target);
        while doc != TERMINATED && !self.admitted(doc) {
            doc = self.inner.advance();
        }
        doc
    }

    fn doc(&self) -> DocId {
        self.inner.doc()
    }

    fn size_hint(&self) -> u32 {
        // Upper bound: filtering only removes docs.
        self.inner.size_hint()
    }
}

impl Scorer for SectionFilteredScorer {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::query::AllQuery;

    fn print(allowed: SectionSet) -> String {
        format!(
            "{:?}",
            SectionFilteredQuery::new(Box::new(AllQuery), Arc::new(allowed))
        )
    }

    /// The page cache keys a search by its query's `Debug` text.
    #[test]
    fn equal_filters_print_the_same() {
        let forward: SectionSet = (0..64).collect();
        let backward: SectionSet = (0..64).rev().collect();
        assert_eq!(print(forward), print(backward));
    }

    #[test]
    fn different_filters_print_differently() {
        let base: SectionSet = (0..64).collect();
        let swapped: SectionSet = (0..63).chain([64]).collect();
        let shorter: SectionSet = (0..63).collect();
        let shifted: SectionSet = (1..65).collect();
        let printed = print(base.clone());
        for other in [swapped, shorter, shifted, SectionSet::default()] {
            assert_ne!(printed, print(other));
        }
        assert_ne!(
            print(SectionSet::default()),
            print([0].into_iter().collect())
        );
        // A huge set prints as a few dozen bytes, not one entry per id.
        let huge: SectionSet = (0..1_000_000).collect();
        assert!(print(huge).len() < 200);
    }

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

    #[test]
    fn cursor_lookup_matches_binary_search_in_any_order() {
        let set: SectionSet = lcg(1).take(500).map(|x| x % 2_000).collect();
        for probes in [
            (0..2_100).collect::<Vec<u64>>(),
            (0..2_100).rev().collect(),
            lcg(2).take(5_000).map(|x| x % 2_100).collect(),
        ] {
            let mut at = 0;
            for probe in probes {
                assert_eq!(
                    set.contains_from(&mut at, probe),
                    set.contains(probe),
                    "{probe}"
                );
            }
        }
        let mut at = 7;
        assert!(!SectionSet::default().contains_from(&mut at, 3));
    }

    #[test]
    fn runs_keep_each_section_once_in_any_arrival_order() {
        let mut runs = SectionRuns::new(None);
        for section in [9, 9, 9, 4, 4, 9, 1, 4, 1] {
            runs.add(section);
        }
        assert_eq!(runs.sections.len(), 6, "one push per run");
        assert_eq!(runs.finish().as_slice(), &[1, 4, 9]);
    }

    #[test]
    fn runs_keep_only_allowed_sections() {
        let allowed: SectionSet = [2, 4, 6, 8].into_iter().collect();
        let mut runs = SectionRuns::new(Some(Arc::new(allowed)));
        for section in [8, 1, 2, 2, 3, 6, 4, 7, 9, 2] {
            runs.add(section);
        }
        assert_eq!(runs.finish().as_slice(), &[2, 4, 6, 8]);
    }

    #[test]
    fn merge_is_the_sorted_union() {
        let parts: Vec<SectionSet> = vec![
            [5, 1, 9].into_iter().collect(),
            SectionSet::default(),
            [2, 9, 11].into_iter().collect(),
            [1, 3].into_iter().collect(),
        ];
        assert_eq!(SectionSet::merge(parts).as_slice(), &[1, 2, 3, 5, 9, 11]);
        let single: SectionSet = [4, 7].into_iter().collect();
        assert_eq!(SectionSet::merge(vec![single.clone()]), single);
        assert!(SectionSet::merge(Vec::new()).is_empty());
    }

    use std::collections::{HashMap, HashSet};

    /// The pre-pass before its rewrite: every word's full set, intersected or counted.
    fn reference(words: &[Vec<u64>], min_required: usize) -> HashSet<u64> {
        let sets: Vec<HashSet<u64>> = words.iter().map(|w| w.iter().copied().collect()).collect();
        if min_required >= words.len() {
            let mut all = sets[0].clone();
            for set in &sets[1..] {
                all = all.intersection(set).copied().collect();
            }
            return all;
        }
        let mut counts: HashMap<u64, usize> = HashMap::new();
        for set in &sets {
            for &section in set {
                *counts.entry(section).or_default() += 1;
            }
        }
        counts
            .into_iter()
            .filter(|&(_, count)| count >= min_required)
            .map(|(section, _)| section)
            .collect()
    }

    /// Runs the pre-pass over in-memory word sets, in `order`.
    fn run(
        words: &[Vec<u64>],
        order: &[usize],
        min_required: usize,
        budget: usize,
    ) -> (SectionSet, bool) {
        sections_reaching(order, min_required, budget, |word, allowed| {
            let mut runs = SectionRuns::new(allowed);
            for &section in &words[word] {
                runs.add(section);
            }
            Ok(runs.finish())
        })
        .unwrap()
    }

    fn rarest_first(words: &[Vec<u64>]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..words.len()).collect();
        order.sort_by_key(|&w| (words[w].len(), w));
        order
    }

    #[test]
    fn pre_pass_matches_the_reference_for_every_threshold_and_order() {
        let mut rng = lcg(7);
        for case in 0..300 {
            let n = 2 + case % 5;
            let universe = 20 + (rng.next().unwrap() % 200);
            let words: Vec<Vec<u64>> = (0..n)
                .map(|w| {
                    // Rare and common words, with duplicates and any order.
                    let size = if w == 0 { 3 } else { rng.next().unwrap() % 300 };
                    (0..size).map(|_| rng.next().unwrap() % universe).collect()
                })
                .collect();
            for min_required in 1..=n {
                let expected = reference(&words, min_required);
                let mut orders = vec![
                    rarest_first(&words),
                    (0..n).collect(),
                    (0..n).rev().collect(),
                ];
                orders[1].rotate_left(case % n);
                for order in orders {
                    let (got, truncated) = run(&words, &order, min_required, usize::MAX);
                    assert!(!truncated);
                    assert_eq!(
                        got.as_slice().iter().copied().collect::<HashSet<_>>(),
                        expected,
                        "case {case} min {min_required} order {order:?}"
                    );
                    assert!(got.as_slice().windows(2).all(|w| w[0] < w[1]));
                }
            }
        }
    }

    #[test]
    fn a_section_first_met_at_the_last_admitting_word_still_counts() {
        // n = 3, m = 2: a section may first appear at word n - m = 1, not at 2.
        let words = vec![vec![1], vec![2], vec![1, 2, 3]];
        assert_eq!(run(&words, &[0, 1, 2], 2, usize::MAX).0.as_slice(), &[1, 2]);
        // n = 4, m = 3: 2 is first seen at word 1 and reaches 3; 3 is first seen at 2.
        let words = vec![vec![1], vec![2, 1], vec![3, 2], vec![1, 2, 3, 4]];
        assert_eq!(
            run(&words, &[0, 1, 2, 3], 3, usize::MAX).0.as_slice(),
            &[1, 2]
        );
        assert_eq!(reference(&words, 3), HashSet::from([1, 2]));
    }

    #[test]
    fn all_words_hold_no_more_than_the_rarest_words_sections() {
        let words = vec![
            (0..10_000).collect(),
            vec![5, 7_000],
            (0..20_000).step_by(2).collect(),
        ];
        stats::take();
        let (got, truncated) = run(&words, &rarest_first(&words), 3, usize::MAX);
        assert_eq!((got.as_slice(), truncated), (&[7_000u64][..], false));
        let (scans, peak) = stats::take();
        assert_eq!(scans, 3);
        assert!(peak <= 2 * 2, "held {peak} entries");
    }

    #[test]
    fn partial_match_drops_sections_that_cannot_reach_the_threshold() {
        // m = 2 of 3: after two words, a section seen once is still alive, and one
        // seen at the last word only is never collected.
        let words = vec![vec![1, 2], vec![2, 3], (0..1_000).collect()];
        stats::take();
        let (got, _) = run(&words, &[0, 1, 2], 2, usize::MAX);
        assert_eq!(got.as_slice(), &[1, 2, 3]);
        let (_, peak) = stats::take();
        assert!(peak <= 3 + 3, "held {peak} entries");
    }

    #[test]
    fn overflow_is_flagged_and_keeps_a_subset() {
        let words: Vec<Vec<u64>> = vec![(0..50).collect(), (25..100).collect(), (0..100).collect()];
        let exact = reference(&words, 2);
        let (got, truncated) = run(&words, &[0, 1, 2], 2, 40);
        assert!(truncated);
        assert!(got.as_slice().iter().all(|s| exact.contains(s)));
        // Within the budget nothing is flagged.
        let (got, truncated) = run(&words, &[0, 1, 2], 2, 100);
        assert!(!truncated);
        assert_eq!(
            got.as_slice().iter().copied().collect::<HashSet<_>>(),
            exact
        );
    }

    #[test]
    fn a_word_with_no_section_ends_an_all_words_pass() {
        let words = vec![vec![], vec![1, 2], vec![2]];
        stats::take();
        assert!(run(&words, &[0, 1, 2], 3, usize::MAX).0.is_empty());
        assert_eq!(stats::take().0, 1);
    }
}
