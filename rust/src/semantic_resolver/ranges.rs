//! Exclusive live line selections. Stored occurrence hints never define this scope.

use super::*;
use otzaria_semantic_search::semantic::resolve::SelectedSlot;
use std::ops::Range;

// A complete plan or an explicit error, never a truncated semantic selection. The
// lexical fallback still uses the same ranges. Shared cached plans have this total
// budget too, rather than retaining sixteen independently large selections.
const OCCURRENCE_BUDGET: usize = LIBRARY_ARRIVALS;

pub(super) fn active(filters: Option<&SearchFilters>) -> bool {
    filters
        .and_then(|filters| filters.line_ranges.as_ref())
        .is_some_and(|ranges| !ranges.is_empty())
}

fn checkpoint(cancel: &CancellationToken) -> Result<(), ResolveError> {
    if cancel.is_cancelled() {
        Err(ResolveError::Cancelled)
    } else {
        Ok(())
    }
}

/// Group ranges once, so planning does not compare every line with every range.
/// Endpoints use u64 so an open end includes u32::MAX.
struct RangeLookup<'a>(BTreeMap<&'a str, Vec<Range<u64>>>);

impl<'a> RangeLookup<'a> {
    fn new(filters: &'a SearchFilters, cancel: &CancellationToken) -> Result<Self, ResolveError> {
        let mut books = BTreeMap::<&str, Vec<Range<u64>>>::new();
        for range in filters.line_ranges.as_deref().unwrap_or_default() {
            checkpoint(cancel)?;
            let start = u64::from(range.start);
            let end = range.end.map(u64::from).unwrap_or(u64::from(u32::MAX) + 1);
            if start < end {
                books.entry(&range.file_path).or_default().push(start..end);
            }
        }
        for ranges in books.values_mut() {
            checkpoint(cancel)?;
            ranges.sort_unstable_by_key(|range| (range.start, range.end));
            let mut merged: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
            for range in ranges.drain(..) {
                checkpoint(cancel)?;
                if let Some(last) = merged.last_mut().filter(|last| last.end >= range.start) {
                    last.end = last.end.max(range.end);
                } else {
                    merged.push(range);
                }
            }
            *ranges = merged;
        }
        Ok(Self(books))
    }

    fn contains(&self, book: &str, ordinal: u32) -> bool {
        self.0.get(book).is_some_and(|ranges| {
            let ordinal = u64::from(ordinal);
            let position = ranges.partition_point(|range| range.end <= ordinal);
            ranges
                .get(position)
                .is_some_and(|range| range.contains(&ordinal))
        })
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::*;
    use otzaria_semantic_search::semantic::types::BookLineRange;

    #[test]
    fn lookup_matches_sidecar_for_overlapping_sparse_and_open_ranges() {
        let filters = SearchFilters {
            line_ranges: Some(vec![
                BookLineRange {
                    file_path: "a".into(),
                    start: 9,
                    end: Some(12),
                },
                BookLineRange {
                    file_path: "a".into(),
                    start: 2,
                    end: Some(5),
                },
                BookLineRange {
                    file_path: "a".into(),
                    start: 4,
                    end: Some(10),
                },
                BookLineRange {
                    file_path: "b".into(),
                    start: u32::MAX,
                    end: None,
                },
                BookLineRange {
                    file_path: "c".into(),
                    start: 3,
                    end: Some(2),
                },
            ]),
            ..Default::default()
        };
        let lookup = RangeLookup::new(&filters, &CancellationToken::new()).unwrap();
        let compiled = filters.compile().unwrap();
        for book in ["a", "b", "c", "other"] {
            for ordinal in (0..15).chain([u32::MAX]) {
                assert_eq!(
                    lookup.contains(book, ordinal),
                    compiled.matches_line(book, u64::from(ordinal))
                );
            }
        }
        let ordinals = [0, 2, 4, 6, 10, 12, u32::MAX];
        let selected: Vec<_> = lookup.0["a"]
            .iter()
            .flat_map(|range| {
                let start = ordinals.partition_point(|ordinal| u64::from(*ordinal) < range.start);
                let end = ordinals.partition_point(|ordinal| u64::from(*ordinal) < range.end);
                ordinals[start..end].iter().copied()
            })
            .collect();
        assert_eq!(selected, [2, 4, 6, 10]);
    }

    #[test]
    fn lookup_honours_cancellation() {
        let filters = SearchFilters {
            line_ranges: Some(vec![BookLineRange {
                file_path: "a".into(),
                start: 0,
                end: None,
            }]),
            ..Default::default()
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            RangeLookup::new(&filters, &cancel),
            Err(ResolveError::Cancelled)
        ));
    }
}

fn budget() -> usize {
    #[cfg(test)]
    {
        LIBRARY_CAP.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        OCCURRENCE_BUDGET
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Occurrence {
    book: Arc<str>,
    ordinal: u32,
    /// The key recomputed at this position (the alias's own key for an alias).
    held: ChunkKey,
    vector: ChunkKey,
    window: u8,
}

pub(super) struct RangePlan {
    generation: u64,
    library: LibraryGeneration,
    selected: Vec<SelectedSlot>,
    occurrences: HashMap<u64, Vec<Occurrence>>,
    cost: usize,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct RangePlanKey {
    view: u64,
    library: LibraryGeneration,
    filter: String,
}

#[derive(Default)]
pub(super) struct RangePlanCache {
    plans: Option<LruCache<RangePlanKey, Arc<RangePlan>>>,
    cost: usize,
}

impl RangePlanCache {
    fn plans(&mut self) -> &mut LruCache<RangePlanKey, Arc<RangePlan>> {
        self.plans
            .get_or_insert_with(|| LruCache::new(NonZeroUsize::new(PLAN_CACHE).unwrap()))
    }

    fn keep(&mut self, key: RangePlanKey, plan: Arc<RangePlan>) {
        if plan.cost > OCCURRENCE_BUDGET {
            return;
        }
        if let Some(old) = self.plans().pop(&key) {
            self.cost -= old.cost;
        }
        while self.cost + plan.cost > OCCURRENCE_BUDGET || self.plans().len() == PLAN_CACHE {
            let Some((_, old)) = self.plans().pop_lru() else {
                break;
            };
            self.cost -= old.cost;
        }
        self.cost += plan.cost;
        self.plans().put(key, plan);
    }
}

impl LiveResolver<'_> {
    fn range_plan_for(&self, filters: Option<&SearchFilters>) -> Result<&RangePlan, ResolveError> {
        let key = plan_key(filters);
        let plan = self
            .range_plans
            .iter()
            .find(|(filter, _)| *filter == key)
            .map(|(_, plan)| plan.as_ref())
            .ok_or_else(|| index_error("the selected line ranges have no complete live plan"))?;
        if plan.library != crate::line_source::query_cache_generation() {
            return Err(index_error(
                "the line sources changed while searching the selected ranges",
            ));
        }
        Ok(plan)
    }

    pub(super) fn plan_ranges(
        &mut self,
        filters: &SearchFilters,
        view: &SetView,
        cancel: &CancellationToken,
    ) -> Result<(), ResolveError> {
        checkpoint(cancel)?;
        #[cfg(test)]
        if FAIL_PLANS.with(std::cell::Cell::get) {
            return Err(index_error("a test made planning fail"));
        }
        let library = crate::line_source::query_cache_generation();
        if self.library.is_some_and(|expected| expected != library) {
            return Err(index_error(
                "the line sources changed before planning the selected ranges",
            ));
        }
        let filter = plan_key(Some(filters));
        let key = RangePlanKey {
            view: view.id(),
            library,
            filter: filter.clone(),
        };
        let kept = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(self.generation)
            .range_plans
            .plans()
            .get(&key)
            .cloned();
        let plan = match kept {
            Some(plan) => plan,
            None => Arc::new(self.build_range_plan(filters, view, library, cancel)?),
        };
        checkpoint(cancel)?;
        if library != crate::line_source::query_cache_generation() {
            return Err(index_error(
                "the line sources changed while planning the selected ranges",
            ));
        }
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(self.generation)
            .range_plans
            .keep(key, Arc::clone(&plan));
        self.range_plans.retain(|(kept, _)| *kept != filter);
        self.range_plans.push((filter, plan));
        Ok(())
    }

    fn build_range_plan(
        &self,
        filters: &SearchFilters,
        view: &SetView,
        library: LibraryGeneration,
        cancel: &CancellationToken,
    ) -> Result<RangePlan, ResolveError> {
        let lookup = RangeLookup::new(filters, cancel)?;
        let mut book_filters = filters.clone();
        book_filters.line_ranges = None;
        let compiled = book_filters.compile();
        let directory = self.directory()?;
        let mut occurrences = HashMap::<u64, Vec<Occurrence>>::new();
        let mut count = 0;
        let mut insert = |occurrence: Occurrence| -> Result<(), ResolveError> {
            checkpoint(cancel)?;
            if count >= budget() {
                return Err(index_error(format!(
                    "the selected line ranges exceed the complete semantic plan budget ({} occurrences); narrow the range",
                    budget(),
                )));
            }
            count += 1;
            occurrences
                .entry(occurrence.vector.column_value())
                .or_default()
                .push(occurrence);
            Ok(())
        };
        for (&name, ranges) in &lookup.0 {
            checkpoint(cancel)?;
            let Some(info) = directory.books.get(name) else {
                continue;
            };
            if info.is_pdf || !admits(compiled.as_ref(), name, info) {
                continue;
            }
            let Some(book) = self.book(name)? else {
                continue;
            };
            for range in ranges {
                checkpoint(cancel)?;
                let start = book
                    .ordinals
                    .partition_point(|ordinal| u64::from(*ordinal) < range.start);
                let end = book
                    .ordinals
                    .partition_point(|ordinal| u64::from(*ordinal) < range.end);
                let mut positions = start..end;
                loop {
                    checkpoint(cancel)?;
                    let positions: Vec<_> = positions.by_ref().take(1024).collect();
                    if positions.is_empty() {
                        break;
                    }
                    let lines: Vec<_> = positions
                        .iter()
                        .map(|&position| (book.docs.as_slice(), position))
                        .collect();
                    let anchors = on_semantic_pool(|| {
                        recompute_chunk_keys_at_with(&self.searcher, &lines, &self.chunker)
                    })
                    .map_err(index_error)?;
                    let addresses: Vec<_> = positions
                        .iter()
                        .map(|&position| book.docs[position])
                        .collect();
                    let windows = on_semantic_pool(|| {
                        recompute_window_keys_at_with(&self.searcher, &addresses, &self.chunker)
                    })
                    .map_err(index_error)?;
                    for ((position, anchor), windows) in
                        positions.into_iter().zip(anchors).zip(windows)
                    {
                        let unavailable = || {
                            index_error(format!(
                            "the text of {name:?} line {} cannot be read for the selected range",
                            book.ordinals[position]
                        ))
                        };
                        let anchor = anchor.ok_or_else(unavailable)?;
                        let windows = windows.ok_or_else(unavailable)?;
                        for (window, held) in anchor
                            .map(|key| (0, key))
                            .into_iter()
                            .chain(windows.iter().copied())
                        {
                            insert(Occurrence {
                                book: Arc::clone(&book.name),
                                ordinal: book.ordinals[position],
                                held,
                                vector: held,
                                window,
                            })?;
                        }
                    }
                }
            }
        }
        checkpoint(cancel)?;
        #[cfg(test)]
        if CANCEL_LOOKUPS.with(std::cell::Cell::get) {
            return Err(ResolveError::Cancelled);
        }
        let wanted: HashSet<_> = occurrences.keys().copied().collect();
        let mut held =
            on_semantic_pool(|| view.live_slots(&wanted, cancel)).ok_or(ResolveError::Cancelled)?;
        let slotted: HashSet<_> = held.iter().map(|slot| slot.key.column_value()).collect();
        let unslotted: HashSet<_> = wanted.difference(&slotted).copied().collect();
        let aliases = view
            .alias_targets(&unslotted, cancel)
            .ok_or(ResolveError::Cancelled)?;
        let mut alias_values = HashSet::new();
        for (anchor, target) in aliases {
            checkpoint(cancel)?;
            let aliases: Vec<_> = occurrences
                .get(&anchor)
                .into_iter()
                .flatten()
                .filter(|occurrence| occurrence.window == 0)
                .map(|occurrence| Occurrence {
                    vector: target,
                    window: ALIAS_WINDOW,
                    ..occurrence.clone()
                })
                .collect();
            if count.saturating_add(aliases.len()) > budget() {
                return Err(index_error("the selected line ranges exceed the complete semantic alias plan budget; narrow the range"));
            }
            count += aliases.len();
            alias_values.insert(target.column_value());
            occurrences
                .entry(target.column_value())
                .or_default()
                .extend(aliases);
        }
        if !alias_values.is_empty() {
            held.extend(
                on_semantic_pool(|| view.live_slots(&alias_values, cancel))
                    .ok_or(ResolveError::Cancelled)?,
            );
        }
        held.sort_unstable();
        held.dedup();
        let mut selected = Vec::new();
        for slot in held {
            checkpoint(cancel)?;
            let mut roles: Vec<_> = occurrences
                .get(&slot.key.column_value())
                .into_iter()
                .flatten()
                .filter(|occurrence| occurrence.vector.same_text(slot.key))
                .map(|occurrence| occurrence.window)
                .collect();
            roles.sort_unstable();
            roles.dedup();
            for window in roles {
                selected.push(SelectedSlot { slot, window });
            }
            if selected.len() > budget() {
                return Err(index_error("the selected line ranges exceed the complete semantic slot plan budget; narrow the range"));
            }
        }
        let admitted: HashSet<_> = selected
            .iter()
            .map(|selected| selected.slot.key.column_value())
            .collect();
        occurrences.retain(|key, _| admitted.contains(key));
        for places in occurrences.values_mut() {
            places.sort_unstable_by(|a, b| {
                (&a.book, a.ordinal, a.window, a.vector, a.held)
                    .cmp(&(&b.book, b.ordinal, b.window, b.vector, b.held))
            });
            places.dedup();
        }
        let cost = selected.len() + occurrences.values().map(Vec::len).sum::<usize>();
        Ok(RangePlan {
            generation: view.generation(),
            library,
            selected,
            occurrences,
            cost,
        })
    }

    pub(super) fn selected_range_slots(
        &self,
        filters: Option<&SearchFilters>,
        set_generation: u64,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<SelectedSlot>>, ResolveError> {
        if !active(filters) {
            return Ok(None);
        }
        checkpoint(cancel)?;
        let plan = self.range_plan_for(filters)?;
        if plan.generation != set_generation {
            return Err(index_error(
                "the vector set changed after planning the selected line ranges",
            ));
        }
        Ok(Some(plan.selected.clone()))
    }

    pub(super) fn resolve_ranges(
        &self,
        hits: &[VectorHit],
        filters: Option<&SearchFilters>,
        cancel: &CancellationToken,
    ) -> Result<Vec<ResolvedLine>, ResolveError> {
        checkpoint(cancel)?;
        let plan = self.range_plan_for(filters)?;
        let filters = filters.expect("range filters");
        let lookup = RangeLookup::new(filters, cancel)?;
        let mut book_filters = filters.clone();
        book_filters.line_ranges = None;
        let compiled = book_filters.compile();
        let mut lines = Vec::new();
        for (hit_index, hit) in hits.iter().enumerate() {
            checkpoint(cancel)?;
            let penalty = |window| match window {
                0 => 0.0,
                ALIAS_WINDOW => self.alias_penalty,
                _ => hit.window_penalty,
            };
            let mut books = BTreeMap::<&Arc<str>, BTreeMap<u32, &Occurrence>>::new();
            for occurrence in plan
                .occurrences
                .get(&hit.key.column_value())
                .into_iter()
                .flatten()
                .filter(|occurrence| occurrence.vector.same_text(hit.key))
            {
                let best = books
                    .entry(&occurrence.book)
                    .or_default()
                    .entry(occurrence.ordinal)
                    .or_insert(occurrence);
                if penalty(occurrence.window)
                    .total_cmp(&penalty(best.window))
                    .is_lt()
                {
                    *best = occurrence;
                }
            }
            let mut fair: Vec<_> = books
                .into_values()
                .flat_map(|book| book.into_values().enumerate())
                .collect();
            fair.sort_by(|(a_rank, a), (b_rank, b)| {
                penalty(a.window)
                    .total_cmp(&penalty(b.window))
                    .then_with(|| (a_rank, &a.book, a.ordinal).cmp(&(b_rank, &b.book, b.ordinal)))
            });
            let mut emitted = 0;
            for (_, occurrence) in fair {
                checkpoint(cancel)?;
                if emitted == MAX_LINES_PER_HIT {
                    break;
                }
                if !lookup.contains(&occurrence.book, occurrence.ordinal) {
                    continue;
                }
                let Some(book) = self.book(&occurrence.book)? else {
                    continue;
                };
                if !admits(compiled.as_ref(), &book.name, &book.info) {
                    continue;
                }
                let Some(position) = book.position(occurrence.ordinal) else {
                    continue;
                };
                let verified = if occurrence.window == 0 || occurrence.window == ALIAS_WINDOW {
                    self.holds(&book, position, occurrence.held)?
                } else {
                    self.window_of(&book, position, occurrence.held)? == Some(occurrence.window)
                };
                if verified {
                    lines.push(self.describe(hit_index, &book, position, occurrence.window)?);
                    emitted += 1;
                }
            }
        }
        checkpoint(cancel)?;
        self.range_plan_for(Some(filters))?;
        Ok(lines)
    }
}
