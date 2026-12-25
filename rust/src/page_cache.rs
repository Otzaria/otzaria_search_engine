//! The ranked hits of recent searches, so that the next page of a search, or its
//! count, does not run the search again.
//!
//! A search is known by its built query and the index snapshot it ran on: the
//! query's `Debug` text is hashed as it is written, so equal queries share an entry
//! however their parameters were spelled, and a snapshot is its segments, in order,
//! with their deletes — a commit that changed the index can never be served an older
//! one, and a reload that changed nothing keeps the entries. A query whose `Debug`
//! text is too large to hash quickly is not cached.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::hash::{DefaultHasher, Hasher};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lru::LruCache;
use tantivy::query::Query;
use tantivy::{DocAddress, Searcher};

/// Searches remembered at once.
const ENTRIES: usize = 16;
/// Bytes the remembered rankings and per-book counts may hold together: 16 broad
/// searches (a 7k-book count map is ~0.5 MiB) with room for long rankings.
const BYTES: usize = 32 << 20;
/// Pages ranked ahead of the one asked for, so the next ones come from the cache.
const PREFETCH_PAGES: usize = 3;
/// The longest ranking kept per order (8 bytes a hit), the depth of the app's export;
/// deeper pages run the search.
const MAX_RANKED: usize = 50_000;
/// Beyond this much `Debug` text a query is not worth fingerprinting.
const MAX_FINGERPRINT_BYTES: usize = 4 << 20;

/// The index snapshot `searcher` reads: its segments in the order its addresses use them,
/// and their deletes. The reader's generation id changes on every reload, even one that
/// found nothing new.
pub(crate) fn snapshot_of(searcher: &Searcher) -> u64 {
    let mut hasher = DefaultHasher::new();
    for reader in searcher.segment_readers() {
        hasher.write(reader.segment_id().uuid_string().as_bytes());
        hasher.write_u64(reader.delete_opstamp().unwrap_or(u64::MAX));
    }
    hasher.finish()
}

/// One search: the index snapshot it ran on, the book order it ranked by and its query's
/// fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PageKey {
    snapshot: u64,
    cache_epoch: u64,
    order: u64,
    query: u128,
}

impl PageKey {
    pub(crate) fn with_epoch(mut self, epoch: u64) -> Self {
        self.cache_epoch = epoch;
        self
    }

    /// `None` when the query is too large to fingerprint. `order` is the epoch of the book
    /// order mapping (`book_order::next_epoch`).
    pub(crate) fn new(snapshot: u64, order: u64, query: &dyn Query) -> Option<Self> {
        let mut writer = FingerprintWriter {
            low: DefaultHasher::new(),
            high: DefaultHasher::new(),
            written: 0,
        };
        writer.high.write_u8(0xA5);
        write!(writer, "{query:?}").ok()?;
        Some(Self {
            snapshot,
            cache_epoch: 0,
            order,
            query: (u128::from(writer.high.finish()) << 64) | u128::from(writer.low.finish()),
        })
    }
}

struct FingerprintWriter {
    low: DefaultHasher,
    high: DefaultHasher,
    written: usize,
}

impl fmt::Write for FingerprintWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.written += s.len();
        if self.written > MAX_FINGERPRINT_BYTES {
            return Err(fmt::Error);
        }
        self.low.write(s.as_bytes());
        self.high.write(s.as_bytes());
        Ok(())
    }
}

/// How many hits to rank for a page at `offset` of `limit` hits, so the following
/// pages are cached too; `None` when that is deeper than the cache keeps. A page past
/// a cached prefix of `ranked` hits at least doubles it, so walking every page ranks
/// the prefix a logarithmic number of times.
///
/// A longer window ranks the same prefix only while a hit's score does not depend on
/// the pruning threshold: true of every ranked query today, but a block-WAND union of
/// bare term queries sums its scores in a threshold-dependent order.
pub(crate) fn ranked_window(offset: u32, limit: u32, ranked: usize) -> Option<usize> {
    let end = offset as usize + limit as usize;
    let grown = if ranked < end { 2 * ranked } else { 0 };
    (limit > 0 && end <= MAX_RANKED).then(|| {
        (end + PREFETCH_PAGES * limit as usize)
            .max(grown)
            .min(MAX_RANKED)
    })
}

/// Heap bytes of a per-book count map, as the cache budgets it.
pub(crate) fn book_counts_bytes(counts: &HashMap<String, u32>) -> usize {
    size_of::<HashMap<String, u32>>()
        + counts.capacity() * (size_of::<(String, u32)>() + 1)
        + counts.keys().map(String::capacity).sum::<usize>()
}

/// The best hits of one order, in order: every hit when `complete`.
struct Ranked {
    addresses: Vec<DocAddress>,
    complete: bool,
}

#[derive(Default)]
struct Entry {
    total: Option<u32>,
    book_counts: Option<Arc<HashMap<String, u32>>>,
    /// Indexed by the caller's order slot.
    ranked: [Option<Arc<Ranked>>; 3],
    /// What `book_counts` and `ranked` hold, counted when stored.
    bytes: usize,
}

impl Entry {
    fn count_bytes(&mut self, book_counts: usize) {
        self.bytes = size_of::<(PageKey, Entry)>()
            + book_counts
            + self
                .ranked
                .iter()
                .flatten()
                .map(|ranked| size_of::<Ranked>() + ranked.addresses.capacity() * 8)
                .sum::<usize>();
    }
}

/// What a cached search answers for one page.
pub(crate) struct CachedPage {
    pub(crate) addresses: Vec<DocAddress>,
    pub(crate) total: Option<u32>,
    pub(crate) book_counts: Option<Arc<HashMap<String, u32>>>,
}

pub(crate) struct PageCache(
    Mutex<LruCache<PageKey, Entry>>,
    AtomicU64,
    Mutex<RetiredSnapshots>,
);

/// Snapshots a commit moved the reader off, most recent last. A search no longer holds a
/// commit off (it runs on the snapshot it started on), so one that ends after the commit
/// would otherwise store results of the old snapshot, which no searcher asks for again.
/// Locked after the cache's own lock, never before it.
#[derive(Default)]
pub(crate) struct RetiredSnapshots(std::collections::VecDeque<u64>);

impl RetiredSnapshots {
    /// Enough for the searches a few commits in a row can leave running.
    const KEPT: usize = 8;

    pub(crate) fn retire(&mut self, snapshot: u64) {
        if !self.has(snapshot) {
            if self.0.len() == Self::KEPT {
                self.0.pop_front();
            }
            self.0.push_back(snapshot);
        }
    }

    /// `snapshot` is read again (a reader can come back to the same segments).
    pub(crate) fn unretire(&mut self, snapshot: u64) {
        self.0.retain(|retired| *retired != snapshot);
    }

    pub(crate) fn has(&self, snapshot: u64) -> bool {
        self.0.contains(&snapshot)
    }
}

impl Default for PageCache {
    fn default() -> Self {
        Self(
            Mutex::new(LruCache::new(
                NonZeroUsize::new(ENTRIES).expect("cache size is non-zero"),
            )),
            AtomicU64::default(),
            Mutex::default(),
        )
    }
}

impl PageCache {
    pub(crate) fn epoch(&self) -> u64 {
        self.1.load(Ordering::Acquire)
    }

    /// The hits `offset..offset + limit` of order `slot`, when this search ranked
    /// that far — and its total and per-book counts, whichever it holds.
    pub(crate) fn page(
        &self,
        key: &PageKey,
        slot: usize,
        offset: u32,
        limit: u32,
    ) -> Option<CachedPage> {
        let mut cache = self.0.lock().unwrap();
        let entry = cache.get(key)?;
        let ranked = entry.ranked[slot].as_ref()?;
        // Saturating: two u32s can overflow a 32-bit usize.
        let end = (offset as usize).saturating_add(limit as usize);
        if end > ranked.addresses.len() && !ranked.complete {
            return None;
        }
        let len = ranked.addresses.len();
        Some(CachedPage {
            addresses: ranked.addresses[(offset as usize).min(len)..end.min(len)].to_vec(),
            total: entry.total,
            book_counts: entry.book_counts.clone(),
        })
    }

    /// How many hits to rank for this page: see [`ranked_window`].
    pub(crate) fn window(
        &self,
        key: &PageKey,
        slot: usize,
        offset: u32,
        limit: u32,
    ) -> Option<usize> {
        let cache = self.0.lock().unwrap();
        let ranked = cache
            .peek(key)
            .and_then(|entry| entry.ranked[slot].as_ref())
            .map_or(0, |ranked| ranked.addresses.len());
        ranked_window(offset, limit, ranked)
    }

    pub(crate) fn total(&self, key: &PageKey) -> Option<u32> {
        let total = self
            .0
            .lock()
            .unwrap()
            .get(key)
            .and_then(|entry| entry.total);
        crate::request_trace::cache(crate::request_trace::Cache::Total, total.is_some());
        total
    }

    pub(crate) fn book_counts(&self, key: &PageKey) -> Option<Arc<HashMap<String, u32>>> {
        let counts = self
            .0
            .lock()
            .unwrap()
            .get(key)
            .and_then(|entry| entry.book_counts.clone());
        crate::request_trace::cache(crate::request_trace::Cache::BookCounts, counts.is_some());
        counts
    }

    /// Records the best `addresses` of order `slot`, ranked with room for `window`
    /// hits: fewer than that means they are all the hits there are.
    pub(crate) fn store_ranked(
        &self,
        key: PageKey,
        slot: usize,
        mut addresses: Vec<DocAddress>,
        window: usize,
    ) {
        let complete = addresses.len() < window;
        addresses.shrink_to_fit();
        let mut cache = self.0.lock().unwrap();
        if key.cache_epoch != self.epoch() || self.2.lock().unwrap().has(key.snapshot) {
            return;
        }
        let entry = cache.get_or_insert_mut(key, Entry::default);
        if complete {
            entry.total.get_or_insert(addresses.len() as u32);
        }
        let longer = entry.ranked[slot]
            .as_ref()
            .is_none_or(|old| !old.complete && old.addresses.len() < addresses.len());
        if longer {
            entry.ranked[slot] = Some(Arc::new(Ranked {
                addresses,
                complete,
            }));
            let counts = entry.book_counts.as_deref().map_or(0, book_counts_bytes);
            entry.count_bytes(counts);
            trim(&mut cache, &key);
        }
    }

    pub(crate) fn store_total(&self, key: PageKey, total: u32) {
        let mut cache = self.0.lock().unwrap();
        if key.cache_epoch != self.epoch() || self.2.lock().unwrap().has(key.snapshot) {
            return;
        }
        cache.get_or_insert_mut(key, Entry::default).total = Some(total);
    }

    pub(crate) fn store_book_counts(&self, key: PageKey, counts: Arc<HashMap<String, u32>>) {
        let mut cache = self.0.lock().unwrap();
        if key.cache_epoch != self.epoch() || self.2.lock().unwrap().has(key.snapshot) {
            return;
        }
        let bytes = book_counts_bytes(&counts);
        let entry = cache.get_or_insert_mut(key, Entry::default);
        entry.book_counts = Some(counts);
        entry.count_bytes(bytes);
        trim(&mut cache, &key);
    }

    /// Drops the searches of any index snapshot but `snapshot`, which no searcher
    /// of this engine reads any more.
    pub(crate) fn retain_snapshot(&self, snapshot: u64) {
        let mut cache = self.0.lock().unwrap();
        self.2.lock().unwrap().unretire(snapshot);
        let stale: Vec<PageKey> = cache
            .iter()
            .filter(|(key, _)| key.snapshot != snapshot)
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            cache.pop(&key);
        }
    }

    pub(crate) fn clear(&self) {
        let mut cache = self.0.lock().unwrap();
        self.1.fetch_add(1, Ordering::AcqRel);
        cache.clear();
    }

    /// No searcher of this engine reads `snapshot` any more: drops its searches, and
    /// stores none of it from now on (see [`RetiredSnapshots`]).
    pub(crate) fn retire(&self, snapshot: u64) {
        let mut cache = self.0.lock().unwrap();
        self.2.lock().unwrap().retire(snapshot);
        let stale: Vec<PageKey> = cache
            .iter()
            .filter(|(key, _)| key.snapshot == snapshot)
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            cache.pop(&key);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.0.lock().unwrap().iter().map(|(_, e)| e.bytes).sum()
    }
}

/// After `stored` grew: drops it alone when it exceeds [`BYTES`], or else evicts the
/// least recent searches until the rest fit.
fn trim(cache: &mut LruCache<PageKey, Entry>, stored: &PageKey) {
    if cache.peek(stored).is_some_and(|entry| entry.bytes > BYTES) {
        cache.pop(stored);
        return;
    }
    while cache.iter().map(|(_, entry)| entry.bytes).sum::<usize>() > BYTES
        && cache.pop_lru().is_some()
    {}
}

impl PageKey {
    pub(crate) fn snapshot(&self) -> u64 {
        self.snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::query::{AllQuery, EmptyQuery, TermQuery};
    use tantivy::schema::{Field, IndexRecordOption};
    use tantivy::Term;

    fn addresses(n: u32) -> Vec<DocAddress> {
        (0..n).map(|doc| DocAddress::new(0, doc)).collect()
    }

    fn term(text: &str) -> TermQuery {
        TermQuery::new(
            Term::from_field_text(Field::from_field_id(0), text),
            IndexRecordOption::Basic,
        )
    }

    #[test]
    fn keys_tell_queries_and_generations_apart() {
        let a = PageKey::new(1, 0, &term("שלום")).unwrap();
        assert_eq!(a, PageKey::new(1, 0, &term("שלום")).unwrap());
        assert_ne!(a, PageKey::new(1, 0, &term("שלומ")).unwrap());
        assert_ne!(a, PageKey::new(2, 0, &term("שלום")).unwrap());
        // Another book order ranks the same hits differently.
        assert_ne!(a, PageKey::new(1, 1, &term("שלום")).unwrap());
        assert_ne!(
            PageKey::new(1, 0, &AllQuery).unwrap(),
            PageKey::new(1, 0, &EmptyQuery).unwrap()
        );
    }

    #[test]
    fn window_ranks_ahead_and_stops_at_the_cap() {
        assert_eq!(ranked_window(0, 100, 0), Some(400));
        assert_eq!(ranked_window(100, 100, 0), Some(500));
        assert_eq!(ranked_window(0, 0, 0), None);
        assert_eq!(ranked_window(49_950, 100, 0), None);
        assert_eq!(ranked_window(49_900, 100, 0), Some(MAX_RANKED));
        // Past a cached prefix the window at least doubles it.
        assert_eq!(ranked_window(400, 200, 400), Some(1_200));
        assert_eq!(ranked_window(1_200, 200, 1_200), Some(2_400));
        assert_eq!(ranked_window(40_000, 200, 30_000), Some(MAX_RANKED));
        // A prefix that holds the page (its counts were missing) grows nothing.
        assert_eq!(ranked_window(100, 100, 4_000), Some(500));
    }

    #[test]
    fn walking_every_page_ranks_the_prefix_a_logarithmic_number_of_times() {
        let cache = PageCache::default();
        let key = PageKey::new(1, 0, &AllQuery).unwrap();
        let hits = 60_000;
        let mut rankings = Vec::new();
        for offset in (0..MAX_RANKED as u32).step_by(200) {
            if cache.page(&key, 0, offset, 200).is_some() {
                continue;
            }
            let window = cache.window(&key, 0, offset, 200).unwrap();
            cache.store_ranked(key, 0, addresses(window.min(hits) as u32), window);
            rankings.push(window);
        }
        assert_eq!(
            rankings,
            [800, 1_600, 3_200, 6_400, 12_800, 25_600, MAX_RANKED]
        );
        let page = cache.page(&key, 0, 49_800, 200).unwrap();
        assert_eq!(page.addresses, addresses(50_000)[49_800..].to_vec());
        assert!(cache.window(&key, 0, 49_900, 200).is_none());
    }

    #[test]
    fn the_cache_keeps_to_its_byte_budget_evicting_the_least_recent() {
        let cache = PageCache::default();
        let counts: HashMap<String, u32> = (0..20_000)
            .map(|book| (format!("/library/a long book path/{book}.txt"), 1))
            .collect();
        let counts = Arc::new(counts);
        let per_entry = book_counts_bytes(&counts) + 3 * MAX_RANKED * 8;
        assert!(per_entry > BYTES / ENTRIES);
        let keys: Vec<PageKey> = (0..ENTRIES as u64)
            .map(|snapshot| PageKey::new(snapshot, 0, &AllQuery).unwrap())
            .collect();
        for key in &keys {
            cache.store_book_counts(*key, Arc::clone(&counts));
            for slot in 0..3 {
                cache.store_ranked(*key, slot, addresses(MAX_RANKED as u32), MAX_RANKED);
            }
            assert!(cache.bytes() <= BYTES);
        }
        let kept = cache.len();
        assert!(kept < ENTRIES && kept >= BYTES / per_entry, "{kept}");
        // The most recent searches stay; the oldest went first.
        assert!(cache.total(&keys[ENTRIES - 1]).is_none());
        assert!(cache.page(&keys[ENTRIES - 1], 2, 0, 10).is_some());
        assert!(cache.page(&keys[0], 0, 0, 10).is_none());
        // The shared map is counted per entry but held once.
        assert_eq!(Arc::strong_count(&counts), kept + 1);
    }

    #[test]
    fn a_search_larger_than_the_budget_is_not_kept() {
        let cache = PageCache::default();
        let key = PageKey::new(1, 0, &AllQuery).unwrap();
        let counts: HashMap<String, u32> = (0..200_000)
            .map(|book| {
                (
                    format!("/a very long library path to one book/{book:0>40}"),
                    1,
                )
            })
            .collect();
        assert!(book_counts_bytes(&counts) > BYTES);
        cache.store_book_counts(key, Arc::new(counts));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn a_search_larger_than_the_budget_evicts_no_other() {
        let cache = PageCache::default();
        let keys: Vec<PageKey> = (0..8)
            .map(|snapshot| PageKey::new(snapshot, 0, &AllQuery).unwrap())
            .collect();
        for key in &keys {
            cache.store_ranked(*key, 0, addresses(100), 400);
        }
        let bytes = cache.bytes();
        let huge = PageKey::new(99, 0, &AllQuery).unwrap();
        let counts: HashMap<String, u32> = (0..200_000)
            .map(|book| {
                (
                    format!("/a very long library path to one book/{book:0>40}"),
                    1,
                )
            })
            .collect();
        cache.store_book_counts(huge, Arc::new(counts));
        assert_eq!(cache.len(), 8);
        assert_eq!(cache.bytes(), bytes);
        assert!(cache.page(&keys[0], 0, 0, 10).is_some());
    }

    #[test]
    fn retaining_a_snapshot_drops_only_the_searches_of_others() {
        let cache = PageCache::default();
        let old = PageKey::new(1, 0, &AllQuery).unwrap();
        let current = PageKey::new(2, 0, &AllQuery).unwrap();
        cache.store_ranked(old, 0, addresses(10), 40);
        cache.store_ranked(current, 0, addresses(10), 40);
        let epoch = cache.epoch();
        cache.retain_snapshot(2);
        assert_eq!(cache.len(), 1);
        assert!(cache.page(&current, 0, 0, 10).is_some());
        assert!(cache.page(&old, 0, 0, 10).is_none());
        assert_eq!(cache.epoch(), epoch);
    }

    #[test]
    fn serves_pages_inside_the_ranking_only() {
        let cache = PageCache::default();
        let key = PageKey::new(1, 0, &AllQuery).unwrap();
        cache.store_ranked(key, 0, addresses(400), 400);
        let page = cache.page(&key, 0, 100, 100).unwrap();
        assert_eq!(page.addresses, addresses(200)[100..].to_vec());
        assert_eq!(page.total, None);
        assert!(cache.page(&key, 0, 350, 100).is_none());
        assert!(cache.page(&key, 1, 0, 100).is_none());
    }

    #[test]
    fn a_complete_ranking_serves_every_page_and_the_total() {
        let cache = PageCache::default();
        let key = PageKey::new(1, 0, &AllQuery).unwrap();
        cache.store_ranked(key, 2, addresses(150), 400);
        assert_eq!(cache.total(&key), Some(150));
        assert_eq!(
            cache.page(&key, 2, 100, 100).unwrap().addresses,
            addresses(150)[100..].to_vec()
        );
        assert!(cache.page(&key, 2, 500, 100).unwrap().addresses.is_empty());
    }

    #[test]
    fn a_longer_ranking_replaces_a_shorter_one() {
        let cache = PageCache::default();
        let key = PageKey::new(1, 0, &AllQuery).unwrap();
        cache.store_ranked(key, 0, addresses(400), 400);
        cache.store_ranked(key, 0, addresses(800), 800);
        assert!(cache.page(&key, 0, 600, 100).is_some());
        cache.store_ranked(key, 0, addresses(200), 200);
        assert!(cache.page(&key, 0, 600, 100).is_some());
        cache.store_total(key, 900);
        assert_eq!(cache.page(&key, 0, 0, 10).unwrap().total, Some(900));
        cache.clear();
        assert!(cache.page(&key, 0, 0, 10).is_none());
    }
    #[test]
    fn results_collected_before_clear_cannot_refill_the_cache() {
        let cache = PageCache::default();
        let key = PageKey::new(1, 0, &AllQuery)
            .unwrap()
            .with_epoch(cache.epoch());
        cache.clear();
        cache.store_ranked(key, 0, addresses(20), 40);
        cache.store_total(key, 20);
        cache.store_book_counts(key, Arc::new(HashMap::from([("book".into(), 20)])));
        assert_eq!(cache.len(), 0);
        let current = key.with_epoch(cache.epoch());
        cache.store_ranked(current, 0, addresses(20), 40);
        assert_eq!(cache.len(), 1);
    }
}
