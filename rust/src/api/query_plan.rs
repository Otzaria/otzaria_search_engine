//! Built advanced queries, remembered by their parameters, so the next page, the
//! count or the facet counts of one search reuse its query: the section pre-pass,
//! the phrase census and the term sets run once per plan, not once per call.
//!
//! A plan is known by every parameter its query is built from, the index snapshot
//! and the page cache's epoch (dictionaries, `release_memory`, book order). It
//! holds the query without the request's cancellation, which each call adds.

use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::AtomicUsize;
use std::sync::Weak;

use tantivy::query::{EnableScoring, Explanation, Weight};
use tantivy::{DocAddress, Searcher};

use crate::request_trace as trace;

use super::*;

/// Plans remembered at once, their bytes together, and the most one may hold.
const PLAN_ENTRIES: usize = 8;
const PLAN_BYTES: usize = 32 << 20;
const MAX_PLAN_BYTES: usize = 16 << 20;

/// Everything an advanced query is built from.
pub(super) struct AdvancedRequest<'a> {
    pub(super) query: &'a str,
    pub(super) negative_query: &'a str,
    pub(super) facets: &'a [String],
    pub(super) distance: u32,
    pub(super) negative_distance: u32,
    pub(super) custom_spacing: &'a HashMap<String, String>,
    pub(super) negative_custom_spacing: &'a HashMap<String, String>,
    pub(super) alternative_words: &'a HashMap<u32, Vec<String>>,
    pub(super) negative_alternative_words: &'a HashMap<u32, Vec<String>>,
    pub(super) search_options: &'a HashMap<String, HashMap<String, bool>>,
    pub(super) negative_search_options: &'a HashMap<String, HashMap<String, bool>>,
    pub(super) voc: SearchText,
    pub(super) scope: &'a SearchScope,
    pub(super) negative_scope: &'a SearchScope,
    pub(super) match_mode: &'a WordMatch,
    pub(super) any_order: bool,
    /// A relevance-ordered search scores matches in tiers.
    pub(super) rank: bool,
    pub(super) ranges: &'a Arc<crate::line_ranges::LineRanges>,
}

type Options = Vec<(String, Vec<(String, bool)>)>;

/// [`AdvancedRequest`] in canonical form, with the snapshot and epoch it was built on.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PlanKey {
    query: String,
    negative_query: String,
    facets: Vec<String>,
    distance: u32,
    negative_distance: u32,
    custom_spacing: Vec<(String, String)>,
    negative_custom_spacing: Vec<(String, String)>,
    alternative_words: Vec<(u32, Vec<String>)>,
    negative_alternative_words: Vec<(u32, Vec<String>)>,
    search_options: Options,
    negative_search_options: Options,
    voc: (bool, bool, bool),
    scope: u8,
    negative_scope: u8,
    match_mode: (u8, u32),
    any_order: bool,
    rank: bool,
    ranges: Arc<crate::line_ranges::LineRanges>,
    snapshot: u64,
    cache_epoch: u64,
}

fn sorted<K: Ord + Clone, V: Clone>(map: &HashMap<K, V>) -> Vec<(K, V)> {
    let mut pairs: Vec<(K, V)> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    pairs
}

fn sorted_options(options: &HashMap<String, HashMap<String, bool>>) -> Options {
    // `false` entries stay: an empty map short-circuits some paths.
    let mut options: Options = options
        .iter()
        .map(|(k, v)| (k.clone(), sorted(v)))
        .collect();
    options.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    options
}

/// Whether `rank` can change the query: only a single word, or an ordered phrase of
/// all the words, outside the vocalized field, is scored in tiers. Otherwise a
/// relevance page and its counts share one plan.
pub(super) fn rank_matters(request: &AdvancedRequest<'_>) -> bool {
    if !request.rank {
        return false;
    }
    // As `build_advanced_query_ranked` derives it: vocalized fields stay unranked.
    let voc_mode = request.voc.or(hebrew_query::options_vocalized_flags(
        request.search_options,
    ));
    if voc_mode.any() {
        return false;
    }
    // One pattern per word on the plain field.
    let words = hebrew_query::split_query_words(&hebrew_query::normalize_for_index(request.query));
    words.len() == 1
        || (matches!(request.scope, SearchScope::WordDistance)
            && matches!(request.match_mode, WordMatch::All))
}

fn scope_tag(scope: &SearchScope) -> u8 {
    match scope {
        SearchScope::WordDistance => 0,
        SearchScope::SameParagraph => 1,
        SearchScope::SameSection => 2,
    }
}

impl PlanKey {
    fn new(request: &AdvancedRequest<'_>, snapshot: u64, cache_epoch: u64) -> Self {
        // No `..`: a new request field must be keyed before this compiles.
        let AdvancedRequest {
            query,
            negative_query,
            facets,
            distance,
            negative_distance,
            custom_spacing,
            negative_custom_spacing,
            alternative_words,
            negative_alternative_words,
            search_options,
            negative_search_options,
            voc,
            scope,
            negative_scope,
            match_mode,
            any_order,
            rank: _,
            ranges,
        } = request;
        Self {
            query: query.to_string(),
            negative_query: negative_query.to_string(),
            facets: facets.to_vec(),
            distance: *distance,
            negative_distance: *negative_distance,
            custom_spacing: sorted(custom_spacing),
            negative_custom_spacing: sorted(negative_custom_spacing),
            alternative_words: sorted(alternative_words),
            negative_alternative_words: sorted(negative_alternative_words),
            search_options: sorted_options(search_options),
            negative_search_options: sorted_options(negative_search_options),
            voc: (voc.nikud, voc.taamim, voc.bold_only),
            scope: scope_tag(scope),
            negative_scope: scope_tag(negative_scope),
            match_mode: match match_mode {
                WordMatch::All => (0, 0),
                WordMatch::AtLeast(count) => (1, *count),
                WordMatch::Most => (2, 0),
            },
            any_order: *any_order,
            rank: rank_matters(request),
            ranges: Arc::clone(ranges),
            snapshot,
            cache_epoch,
        }
    }

    fn fingerprint(&self) -> u128 {
        let (mut low, mut high) = (DefaultHasher::new(), DefaultHasher::new());
        high.write_u8(0x3D);
        self.hash(&mut low);
        self.hash(&mut high);
        (u128::from(high.finish()) << 64) | u128::from(low.finish())
    }

    fn bytes(&self) -> usize {
        let strings = |v: &[String]| v.iter().map(|s| s.len() + 24).sum::<usize>();
        std::mem::size_of::<Self>()
            + self.query.len()
            + self.negative_query.len()
            + strings(&self.facets)
            + [&self.custom_spacing, &self.negative_custom_spacing]
                .into_iter()
                .flatten()
                .map(|(k, v)| k.len() + v.len() + 48)
                .sum::<usize>()
            + [&self.alternative_words, &self.negative_alternative_words]
                .into_iter()
                .flatten()
                .map(|(_, words)| strings(words) + 32)
                .sum::<usize>()
            + [&self.search_options, &self.negative_search_options]
                .into_iter()
                .flatten()
                .map(|(k, v)| k.len() + 48 + v.iter().map(|(o, _)| o.len() + 32).sum::<usize>())
                .sum::<usize>()
    }
}

/// A built advanced query and what its highlighting needs.
pub(super) struct AdvancedPlan {
    query: Arc<dyn Query>,
    fingerprint: u128,
    pub(super) regex_terms: Vec<String>,
    pub(super) proximity: Proximity,
    pub(super) acronym_alts: Vec<Vec<String>>,
    /// Truncation of the positive and negative queries together.
    pub(super) truncated: bool,
}

impl AdvancedPlan {
    pub(super) fn query(&self) -> Box<dyn Query> {
        Box::new(PlannedQuery {
            inner: Arc::clone(&self.query),
            fingerprint: self.fingerprint,
        })
    }
}

/// A plan's query. Its `Debug` is the plan's fingerprint alone, so the page cache
/// keys it in a few bytes instead of formatting every term and section.
#[derive(Clone)]
pub(super) struct PlannedQuery {
    inner: Arc<dyn Query>,
    fingerprint: u128,
}

impl std::fmt::Debug for PlannedQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PlannedQuery({:032x})", self.fingerprint)
    }
}

impl Query for PlannedQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        self.inner.weight(enable_scoring)
    }

    fn explain(&self, searcher: &Searcher, doc: DocAddress) -> tantivy::Result<Explanation> {
        self.inner.explain(searcher, doc)
    }

    fn count(&self, searcher: &Searcher) -> tantivy::Result<usize> {
        self.inner.count(searcher)
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

thread_local! {
    static METER: RefCell<Option<Arc<AtomicUsize>>> = const { RefCell::new(None) };
}

/// The bytes a plan being built holds. Captured by [`TermExpansionScope`] on the
/// request thread, like its cancellation; a no-op outside a plan build.
#[frb(ignore)]
#[derive(Clone, Default)]
pub(super) struct PlanMeter(Option<Arc<AtomicUsize>>);

impl PlanMeter {
    pub(super) fn current() -> Self {
        Self(METER.with(|meter| meter.borrow().clone()))
    }

    pub(super) fn add(&self, bytes: usize) {
        if let Some(meter) = &self.0 {
            meter.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    /// The bytes `run` meters on this thread.
    #[cfg(test)]
    pub(super) fn metering<T>(run: impl FnOnce() -> T) -> (T, usize) {
        let meter = Arc::new(AtomicUsize::new(0));
        let result = {
            let _metering = Self::install(&meter);
            run()
        };
        (result, meter.load(Ordering::Relaxed))
    }

    /// Meters this thread's work until the guard drops.
    fn install(meter: &Arc<AtomicUsize>) -> impl Drop {
        struct Restore(Option<Arc<AtomicUsize>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                METER.with(|meter| *meter.borrow_mut() = self.0.take());
            }
        }
        Restore(METER.with(|slot| slot.borrow_mut().replace(Arc::clone(meter))))
    }
}

struct Entries {
    lru: LruCache<PlanKey, (Arc<AdvancedPlan>, usize)>,
    bytes: usize,
}

#[frb(ignore)]
pub(super) struct PlanCache {
    entries: Mutex<Entries>,
    work: crate::highlight_cache::WorkGate<PlanKey>,
    /// Plans built but not kept, for the calls that waited on their build.
    handed: Mutex<HashMap<PlanKey, Weak<AdvancedPlan>>>,
}

impl Default for PlanCache {
    fn default() -> Self {
        Self {
            entries: Mutex::new(Entries {
                lru: LruCache::new(NonZeroUsize::new(PLAN_ENTRIES).expect("non-zero")),
                bytes: 0,
            }),
            work: Default::default(),
            handed: Mutex::default(),
        }
    }
}

impl PlanCache {
    fn get(&self, key: &PlanKey) -> Option<Arc<AdvancedPlan>> {
        let mut entries = self.entries.lock().unwrap();
        entries.lru.get(key).map(|(plan, _)| Arc::clone(plan))
    }

    /// The plan the owner of `key`'s build could not keep: `Some(None)` once every
    /// caller has dropped it.
    fn handed(&self, key: &PlanKey) -> Option<Option<Arc<AdvancedPlan>>> {
        let handed = self.handed.lock().unwrap();
        handed.get(key).map(Weak::upgrade)
    }

    fn hand_over(&self, key: PlanKey, plan: &Arc<AdvancedPlan>) {
        let mut handed = self.handed.lock().unwrap();
        handed.retain(|_, plan| plan.strong_count() > 0);
        handed.insert(key, Arc::downgrade(plan));
    }

    /// Stores `plan` unless `current_epoch` moved past its key, and says whether it
    /// did. Plans of another snapshot or epoch can no longer be asked for, so they go.
    fn put(
        &self,
        key: PlanKey,
        plan: Arc<AdvancedPlan>,
        bytes: usize,
        current_epoch: impl Fn() -> u64,
    ) -> bool {
        if bytes > MAX_PLAN_BYTES {
            return false;
        }
        let mut entries = self.entries.lock().unwrap();
        if key.cache_epoch != current_epoch() {
            return false;
        }
        self.handed.lock().unwrap().remove(&key);
        let stale: Vec<PlanKey> = entries
            .lru
            .iter()
            .filter(|(old, _)| old.snapshot != key.snapshot || old.cache_epoch != key.cache_epoch)
            .map(|(old, _)| old.clone())
            .collect();
        for old in stale {
            if let Some((_, freed)) = entries.lru.pop(&old) {
                entries.bytes -= freed;
            }
        }
        if let Some((_, (_, freed))) = entries.lru.push(key, (plan, bytes)) {
            entries.bytes -= freed;
        }
        entries.bytes += bytes;
        while entries.bytes > PLAN_BYTES {
            let Some((_, (_, freed))) = entries.lru.pop_lru() else {
                break;
            };
            entries.bytes -= freed;
        }
        true
    }

    /// Drops the plans of every other index snapshot; they can no longer be asked for.
    pub(super) fn retain_snapshot(&self, snapshot: u64) {
        let mut entries = self.entries.lock().unwrap();
        let stale: Vec<PlanKey> = entries
            .lru
            .iter()
            .filter(|(key, _)| key.snapshot != snapshot)
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            if let Some((_, freed)) = entries.lru.pop(&key) {
                entries.bytes -= freed;
            }
        }
        drop(entries);
        self.handed
            .lock()
            .unwrap()
            .retain(|key, _| key.snapshot == snapshot);
        self.work.clear_idle();
    }

    pub(super) fn clear(&self) {
        let mut entries = self.entries.lock().unwrap();
        entries.lru.clear();
        entries.bytes = 0;
        drop(entries);
        self.handed.lock().unwrap().clear();
        self.work.clear_idle();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.lock().unwrap().lru.len()
    }
}

#[cfg(test)]
pub(super) mod stats {
    use std::cell::Cell;

    thread_local! {
        static BUILDS: Cell<usize> = const { Cell::new(0) };
        static CENSUS: Cell<usize> = const { Cell::new(0) };
    }

    pub(in crate::api::search_engine) fn built() {
        BUILDS.with(|b| b.set(b.get() + 1));
    }

    pub(in crate::api::search_engine) fn census() {
        CENSUS.with(|c| c.set(c.get() + 1));
    }

    /// Plans built and phrase censuses run on this thread since the last call.
    pub(in crate::api::search_engine) fn take() -> (usize, usize) {
        (BUILDS.with(|b| b.replace(0)), CENSUS.with(|c| c.replace(0)))
    }
}

impl SearchEngine {
    /// The plan of `request`: remembered, or built once however many calls ask for
    /// it at the same time. A failed or cancelled build stores nothing, and a call
    /// waiting on it builds its own.
    pub(super) fn advanced_plan(&self, request: AdvancedRequest<'_>) -> Result<Arc<AdvancedPlan>> {
        let snapshot = page_cache::snapshot_of(&self.index_reader.searcher());
        let key = PlanKey::new(&request, snapshot, self.page_cache.epoch());
        let hit = |plan| {
            trace::cache(trace::Cache::Plan, true);
            Ok(plan)
        };
        if let Some(plan) = self.plan_cache.get(&key) {
            return hit(plan);
        }
        let work = self.plan_cache.work.enter(key.clone())?;
        if let Some(plan) = self.plan_cache.get(&key) {
            return hit(plan);
        }
        // A plan its owner could not keep is shared with those who waited on it. Once it is
        // gone, the next waiter rebuilds it still holding `work`, then hands it on in turn.
        let _work = match self.plan_cache.handed(&key) {
            Some(Some(plan)) => return hit(plan),
            Some(None) => None,
            None => work,
        };
        trace::cache(trace::Cache::Plan, false);
        let meter = Arc::new(AtomicUsize::new(0));
        let built = {
            let _metering = PlanMeter::install(&meter);
            self.build_advanced_plan(&request, key.fingerprint())
        };
        // A cancelled build may hold scans that stopped early, or fail as an internal
        // error: either way it reports the cancellation.
        crate::lexical_cancellation::check_current()?;
        let plan = Arc::new(built?);
        let bytes = key.bytes() + meter.load(Ordering::Relaxed);
        let stored = page_cache::snapshot_of(&self.index_reader.searcher()) == snapshot
            && self
                .plan_cache
                .put(key.clone(), Arc::clone(&plan), bytes, || {
                    self.page_cache.epoch()
                });
        if !stored {
            self.plan_cache.hand_over(key, &plan);
        }
        Ok(plan)
    }

    fn build_advanced_plan(
        &self,
        request: &AdvancedRequest<'_>,
        fingerprint: u128,
    ) -> Result<AdvancedPlan> {
        #[cfg(test)]
        stats::built();
        let AdvancedRequest {
            query,
            negative_query,
            facets,
            distance,
            negative_distance,
            custom_spacing,
            negative_custom_spacing,
            alternative_words,
            negative_alternative_words,
            search_options,
            negative_search_options,
            voc,
            scope,
            negative_scope,
            match_mode,
            any_order,
            rank: _,
            ranges,
        } = request;
        let (query, regex_terms, proximity, truncated, acronym_alts) = self
            .build_advanced_query_ranked(
                query,
                *distance,
                custom_spacing,
                *any_order,
                alternative_words,
                search_options,
                facets.to_vec(),
                voc,
                scope,
                match_mode,
                true,
                rank_matters(request),
                ranges,
            )?;
        let (query, truncated) = self.apply_advanced_negative_query(
            query,
            truncated,
            negative_query,
            *negative_distance,
            negative_custom_spacing,
            negative_alternative_words,
            negative_search_options,
            voc,
            negative_scope,
            *any_order,
            ranges,
        )?;
        Ok(AdvancedPlan {
            query: Arc::from(query),
            fingerprint,
            regex_terms,
            proximity,
            acronym_alts,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Owned {
        query: String,
        negative_query: String,
        facets: Vec<String>,
        distance: u32,
        negative_distance: u32,
        custom_spacing: HashMap<String, String>,
        negative_custom_spacing: HashMap<String, String>,
        alternative_words: HashMap<u32, Vec<String>>,
        negative_alternative_words: HashMap<u32, Vec<String>>,
        search_options: HashMap<String, HashMap<String, bool>>,
        negative_search_options: HashMap<String, HashMap<String, bool>>,
        voc: SearchText,
        scope: SearchScope,
        negative_scope: SearchScope,
        match_mode: WordMatch,
        any_order: bool,
        rank: bool,
        ranges: Arc<crate::line_ranges::LineRanges>,
    }

    impl Owned {
        fn base() -> Self {
            Self {
                query: "משה רבנו".into(),
                negative_query: "פרעה".into(),
                facets: vec!["/root".into()],
                distance: 2,
                negative_distance: 1,
                custom_spacing: HashMap::from([("0".into(), "3".into())]),
                negative_custom_spacing: HashMap::new(),
                alternative_words: HashMap::from([(0, vec!["משלי".into()])]),
                negative_alternative_words: HashMap::new(),
                search_options: HashMap::from([(
                    "משה_0".into(),
                    HashMap::from([("קידומות".into(), true), ("סיומות".into(), false)]),
                )]),
                negative_search_options: HashMap::new(),
                voc: SearchText::new(false, false),
                scope: SearchScope::WordDistance,
                negative_scope: SearchScope::WordDistance,
                match_mode: WordMatch::All,
                any_order: false,
                rank: false,
                ranges: Arc::default(),
            }
        }

        fn key(&self, snapshot: u64, epoch: u64) -> PlanKey {
            PlanKey::new(
                &AdvancedRequest {
                    query: &self.query,
                    negative_query: &self.negative_query,
                    facets: &self.facets,
                    distance: self.distance,
                    negative_distance: self.negative_distance,
                    custom_spacing: &self.custom_spacing,
                    negative_custom_spacing: &self.negative_custom_spacing,
                    alternative_words: &self.alternative_words,
                    negative_alternative_words: &self.negative_alternative_words,
                    search_options: &self.search_options,
                    negative_search_options: &self.negative_search_options,
                    voc: self.voc,
                    scope: &self.scope,
                    negative_scope: &self.negative_scope,
                    match_mode: &self.match_mode,
                    any_order: self.any_order,
                    rank: self.rank,
                    ranges: &self.ranges,
                },
                snapshot,
                epoch,
            )
        }
    }

    fn range(start: u32) -> Arc<crate::line_ranges::LineRanges> {
        crate::line_ranges::LineRanges::new(&[BookLineRange {
            file_path: "/books/a.txt".into(),
            start,
            end: Some(start + 5),
        }])
        .unwrap()
    }

    /// Every parameter, the snapshot and the epoch each give another plan.
    #[test]
    fn every_parameter_changes_the_key_and_fingerprint() {
        let base = Owned::base().key(1, 1);
        type Change = (&'static str, fn(&mut Owned));
        let changes: Vec<Change> = vec![
            ("query", |r| r.query = "משה רבינו".into()),
            ("negative_query", |r| r.negative_query = "פרעה מצרים".into()),
            ("facets", |r| r.facets.push("/other".into())),
            ("facet order", |r| r.facets.insert(0, "/other".into())),
            ("distance", |r| r.distance = 3),
            ("negative_distance", |r| r.negative_distance = 2),
            ("custom_spacing", |r| {
                r.custom_spacing.insert("0".into(), "4".into());
            }),
            ("negative_custom_spacing", |r| {
                r.negative_custom_spacing.insert("0".into(), "1".into());
            }),
            ("alternative_words", |r| {
                r.alternative_words.get_mut(&0).unwrap().push("משלו".into());
            }),
            ("alternative word slot", |r| {
                let words = r.alternative_words.remove(&0).unwrap();
                r.alternative_words.insert(1, words);
            }),
            ("negative_alternative_words", |r| {
                r.negative_alternative_words.insert(0, vec!["פרעו".into()]);
            }),
            ("search_options", |r| {
                r.search_options
                    .get_mut("משה_0")
                    .unwrap()
                    .insert("סיומות".into(), true);
            }),
            ("search_options false entry", |r| {
                r.search_options
                    .insert("רבנו_1".into(), HashMap::from([("כתיב מלא".into(), false)]));
            }),
            ("negative_search_options", |r| {
                r.negative_search_options
                    .insert("פרעה_0".into(), HashMap::from([("קידומות".into(), true)]));
            }),
            ("nikud", |r| r.voc = SearchText::new(true, false)),
            ("taamim", |r| r.voc = SearchText::new(false, true)),
            ("bold only", |r| {
                r.voc = SearchText::new(false, false).in_bold(Some(true))
            }),
            ("scope", |r| r.scope = SearchScope::SameSection),
            ("negative_scope", |r| {
                r.negative_scope = SearchScope::SameParagraph
            }),
            ("match_mode most", |r| r.match_mode = WordMatch::Most),
            ("match_mode at least", |r| {
                r.match_mode = WordMatch::AtLeast(2)
            }),
            ("any_order", |r| r.any_order = true),
            ("rank", |r| r.rank = true),
            ("ranges", |r| r.ranges = range(10)),
        ];
        let mut seen = vec![base.fingerprint()];
        for (name, change) in changes {
            let mut request = Owned::base();
            change(&mut request);
            let key = request.key(1, 1);
            assert!(key != base, "{name} kept the key");
            assert!(
                !seen.contains(&key.fingerprint()),
                "{name} kept the fingerprint"
            );
            seen.push(key.fingerprint());
        }
        let mut other_count = Owned::base();
        other_count.match_mode = WordMatch::AtLeast(3);
        assert!(other_count.key(1, 1) != Owned::base().key(1, 1));
        let mut other_range = Owned::base();
        other_range.ranges = range(20);
        let mut first_range = Owned::base();
        first_range.ranges = range(10);
        assert!(other_range.key(1, 1) != first_range.key(1, 1));
        // The index snapshot and the page cache's epoch.
        assert!(Owned::base().key(2, 1) != base);
        assert!(Owned::base().key(1, 2) != base);
        assert_ne!(Owned::base().key(2, 1).fingerprint(), base.fingerprint());
        assert_ne!(Owned::base().key(1, 2).fingerprint(), base.fingerprint());
    }

    #[test]
    fn equal_parameters_share_a_key_however_maps_were_filled() {
        let mut a = Owned::base();
        let mut b = Owned::base();
        for i in 0..32u32 {
            a.custom_spacing.insert(i.to_string(), "1".into());
            a.alternative_words.insert(i + 5, vec![i.to_string()]);
        }
        for i in (0..32u32).rev() {
            b.custom_spacing.insert(i.to_string(), "1".into());
            b.alternative_words.insert(i + 5, vec![i.to_string()]);
        }
        assert!(a.key(1, 1) == b.key(1, 1));
        assert_eq!(a.key(1, 1).fingerprint(), b.key(1, 1).fingerprint());
    }

    #[test]
    fn planned_query_prints_only_its_fingerprint() {
        let plan = AdvancedPlan {
            query: Arc::new(TermSetQuery::new((0..10_000).map(|i| {
                Term::from_field_text(Field::from_field_id(0), &format!("מילה{i}"))
            }))),
            fingerprint: 7,
            regex_terms: Vec::new(),
            proximity: Proximity::Ordered(Vec::new()),
            acronym_alts: Vec::new(),
            truncated: false,
        };
        let printed = format!("{:?}", plan.query());
        assert_eq!(printed, format!("PlannedQuery({:032x})", 7));
    }

    #[test]
    fn the_cache_keeps_within_its_byte_budget_and_drops_stale_snapshots() {
        let cache = PlanCache::default();
        let plan = |fp| {
            Arc::new(AdvancedPlan {
                query: Arc::new(tantivy::query::EmptyQuery),
                fingerprint: fp,
                regex_terms: Vec::new(),
                proximity: Proximity::Ordered(Vec::new()),
                acronym_alts: Vec::new(),
                truncated: false,
            })
        };
        let key = |q: &str, snapshot| {
            let mut r = Owned::base();
            r.query = q.into();
            r.key(snapshot, 0)
        };
        // Over the per-plan limit: served, never kept.
        cache.put(key("a", 1), plan(1), MAX_PLAN_BYTES + 1, || 0);
        assert_eq!(cache.len(), 0);
        cache.put(key("a", 1), plan(1), MAX_PLAN_BYTES, || 0);
        cache.put(key("b", 1), plan(2), MAX_PLAN_BYTES, || 0);
        cache.put(key("c", 1), plan(3), 1, || 0);
        // 16 + 16 + 1 MiB is over the budget: the least recent goes.
        assert!(cache.get(&key("a", 1)).is_none());
        assert_eq!(cache.len(), 2);
        // A plan of a newer snapshot retires the older ones.
        cache.put(key("d", 2), plan(4), 1, || 0);
        assert_eq!(cache.len(), 1);
        // A plan built before the epoch moved is not kept.
        cache.put(key("e", 2), plan(5), 1, || 1);
        assert!(cache.get(&key("e", 2)).is_none());
        cache.clear();
        assert_eq!(cache.len(), 0);
    }
}
