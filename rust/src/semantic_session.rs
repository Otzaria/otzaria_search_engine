//! A semantic search's results in the order shown, so its next pages continue them: a wider
//! window fuses into another order, and recomputing each page would repeat or skip lines.

use lru::LruCache;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tantivy::Searcher;

/// How many searches' sessions are kept: the one on screen, and a few the user may go back to.
pub(crate) const SESSION_CAPACITY: usize = 4;

/// How long a session no page was asked of is kept.
pub(crate) const SESSION_TTL: Duration = Duration::from_secs(10 * 60);

/// Bytes the kept sessions may hold together, by [`SemanticSession::heap_bytes`]. A session
/// at the full candidate window of ordinary lines holds about 10MiB, so four such fit; a
/// session of long lines is what this bounds. The current session is kept whatever its size.
pub(crate) const SESSION_BYTES: usize = 64 << 20;

/// Ended result lists remembered, so that a page of one still running is not kept.
const ENDED: usize = 64;

/// Everything that decides what a session's pages are.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SessionKey {
    /// An optional caller-owned identifier for one result list.
    pub(crate) pagination_session_id: Option<String>,
    pub(crate) query: String,
    /// Sorted and deduplicated: the filter is a set.
    pub(crate) facets: Vec<String>,
    /// The lexical mode, retrieval mode, grouping, match options and every ranking parameter.
    pub(crate) options: String,
    /// The index's segments and their deletes, in order: a reload that changed neither keeps
    /// the session, whose addresses then hold in the new searcher too.
    pub(crate) index_content: u64,
    pub(crate) library_generation: crate::semantic_resolver::LibraryGeneration,
    pub(crate) vectors_generation: Option<u64>,
    pub(crate) epoch: u64,
}

/// The group a result stands for, under the grouping the search asked for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum GroupKey {
    Section(String, u64),
    Text(u64),
}

/// A line, by its book and its id.
pub(crate) type LineKey = (String, u64);

/// What a result holds in a session besides itself: its line, the lines grouped under it,
/// and its group.
struct Holds {
    line: LineKey,
    siblings: Vec<LineKey>,
    group: Option<GroupKey>,
}

/// One search's results so far, in the order shown. `E` is a result, `S` what else the
/// engine keeps for the search.
pub(crate) struct SemanticSession<E, S> {
    /// The searcher every address in the session belongs to, and every expansion reads.
    pub(crate) searcher: Searcher,
    entries: Vec<E>,
    /// What each of `entries` holds.
    holds: Vec<Holds>,
    /// Lines taken with no result, such as stale ones, and the lines grouped under them.
    dropped: HashSet<LineKey>,
    seen: HashSet<LineKey>,
    seen_groups: HashSet<GroupKey>,
    /// How many results, from the first, a page has shown. Those after them were fused in a
    /// narrower window than the next expansion's, which ranks them again.
    shown: usize,
    /// The candidate window the last expansion fused.
    pub(crate) window: u32,
    /// No wider window can add a result.
    pub(crate) exhausted: bool,
    pub(crate) state: S,
}

/// The results expansions found. Only a successfully painted page freezes its entries as shown.
pub(crate) struct Additions<E> {
    entries: Vec<E>,
    holds: Vec<Holds>,
    seen: HashSet<LineKey>,
    groups: HashSet<GroupKey>,
    dropped: HashSet<LineKey>,
    /// What the session's shown results and dropped lines hold, when the results nobody was
    /// shown are ranked again: the expansions admit lines by these instead of the session's.
    reopened: Option<(HashSet<LineKey>, HashSet<GroupKey>)>,
    /// The ranking changed, so entries from the old window must not be shown later.
    discard_unshown: bool,
}

impl<E> Default for Additions<E> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            holds: Vec::new(),
            seen: HashSet::new(),
            groups: HashSet::new(),
            dropped: HashSet::new(),
            reopened: None,
            discard_unshown: false,
        }
    }
}

impl<E> Additions<E> {
    /// Whether none of what `holds` holds was taken here.
    fn leaves(&self, holds: &Holds) -> bool {
        !self.seen.contains(&holds.line)
            && !holds.siblings.iter().any(|line| self.seen.contains(line))
            && !holds
                .group
                .as_ref()
                .is_some_and(|group| self.groups.contains(group))
    }
}

impl<E, S> SemanticSession<E, S> {
    pub(crate) fn new(searcher: Searcher, state: S) -> Self {
        Self {
            searcher,
            entries: Vec::new(),
            holds: Vec::new(),
            dropped: HashSet::new(),
            seen: HashSet::new(),
            seen_groups: HashSet::new(),
            shown: 0,
            window: 0,
            exhausted: false,
            state,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Order a fully collected session before any page has been shown. A result and its
    /// held line/group identities move together, so later duplicate checks remain valid.
    pub(crate) fn order_before_showing(
        &mut self,
        mut compare: impl FnMut(&E, &E) -> std::cmp::Ordering,
    ) {
        assert_eq!(self.shown, 0, "cannot reorder pages already shown");
        let entries = std::mem::take(&mut self.entries);
        let holds = std::mem::take(&mut self.holds);
        let mut paired: Vec<_> = entries.into_iter().zip(holds).collect();
        paired.sort_by(|(first, _), (second, _)| compare(first, second));
        (self.entries, self.holds) = paired.into_iter().unzip();
    }

    /// Roughly what the session holds on the heap; `entry` gives what a result holds beyond
    /// its own size.
    pub(crate) fn heap_bytes(&self, entry: impl Fn(&E) -> usize) -> usize {
        use std::mem::size_of;
        let group = |group: &GroupKey| match group {
            GroupKey::Section(book, _) => book.capacity(),
            GroupKey::Text(_) => 0,
        };
        let lines = |lines: &HashSet<LineKey>| {
            lines.capacity() * (size_of::<LineKey>() + 1)
                + lines.iter().map(|line| line.0.capacity()).sum::<usize>()
        };
        let holds: usize = self
            .holds
            .iter()
            .map(|holds| {
                holds.line.0.capacity()
                    + holds.siblings.capacity() * size_of::<LineKey>()
                    + holds
                        .siblings
                        .iter()
                        .map(|line| line.0.capacity())
                        .sum::<usize>()
                    + holds.group.as_ref().map_or(0, group)
            })
            .sum();
        self.entries.capacity() * size_of::<E>()
            + self.entries.iter().map(entry).sum::<usize>()
            + self.holds.capacity() * size_of::<Holds>()
            + holds
            + lines(&self.seen)
            + lines(&self.dropped)
            + self.seen_groups.capacity() * (size_of::<GroupKey>() + 1)
            + self.seen_groups.iter().map(group).sum::<usize>()
    }

    /// The results from `offset`, at most `limit` of them.
    pub(crate) fn page(&self, offset: u32, limit: u32) -> &[E] {
        let start = (offset as usize).min(self.entries.len());
        let end = start.saturating_add(limit as usize).min(self.entries.len());
        &self.entries[start..end]
    }

    pub(crate) fn has_shown_page(&self, offset: u32, limit: u32) -> bool {
        let start = offset as usize;
        let end = start.saturating_add(limit as usize).min(self.entries.len());
        start < end && end <= self.shown
    }

    /// Mark the page from `offset` shown: it, and every result before it, keep their places.
    pub(crate) fn show(&mut self, offset: u32, limit: u32) {
        let start = offset as usize;
        if start < self.entries.len() {
            let end = start.saturating_add(limit as usize).min(self.entries.len());
            self.shown = self.shown.max(end);
        }
    }

    /// Where an expansion's results go: after the shown results, with the results nobody was
    /// shown taken back, so that the wider window ranks them with its own.
    pub(crate) fn reopen(&self) -> Additions<E> {
        self.reopen_unshown(false)
    }

    /// Re-rank the unshown entries using another query vector.
    pub(crate) fn replace_unshown(&self) -> Additions<E> {
        self.reopen_unshown(true)
    }

    fn reopen_unshown(&self, discard_unshown: bool) -> Additions<E> {
        if self.shown == self.entries.len() {
            return Additions::default();
        }
        let mut seen = self.dropped.clone();
        let mut groups = HashSet::new();
        for holds in &self.holds[..self.shown] {
            seen.insert(holds.line.clone());
            seen.extend(holds.siblings.iter().cloned());
            groups.extend(holds.group.clone());
        }
        Additions {
            reopened: Some((seen, groups)),
            discard_unshown,
            ..Additions::default()
        }
    }

    /// How many results the session holds once `additions` is committed.
    pub(crate) fn len_with(&self, additions: &Additions<E>) -> usize {
        if additions.reopened.is_none() {
            return self.entries.len() + additions.entries.len();
        }
        let kept = if additions.discard_unshown {
            0
        } else {
            self.holds[self.shown..]
                .iter()
                .filter(|holds| additions.leaves(holds))
                .count()
        };
        self.shown + additions.entries.len() + kept
    }

    /// Whether neither the session nor `additions` holds `line`, or the group it stands for.
    pub(crate) fn admits(
        &self,
        additions: &Additions<E>,
        line: &LineKey,
        group: Option<&GroupKey>,
    ) -> bool {
        let (seen, seen_groups) = match &additions.reopened {
            Some((seen, groups)) => (seen, groups),
            None => (&self.seen, &self.seen_groups),
        };
        let seen = |line: &LineKey| seen.contains(line) || additions.seen.contains(line);
        let grouped =
            |group: &GroupKey| seen_groups.contains(group) || additions.groups.contains(group);
        !seen(line) && !group.is_some_and(grouped)
    }

    /// Take `line`, the lines grouped under it, and its group as shown, with `entry` as its
    /// result; `None` for a line that will never be shown, such as a stale one.
    pub(crate) fn take<'a>(
        additions: &mut Additions<E>,
        line: LineKey,
        siblings: impl IntoIterator<Item = &'a LineKey>,
        group: Option<GroupKey>,
        entry: Option<E>,
    ) {
        let siblings: Vec<LineKey> = siblings.into_iter().cloned().collect();
        additions.seen.insert(line.clone());
        additions.seen.extend(siblings.iter().cloned());
        match entry {
            Some(entry) => {
                additions.groups.extend(group.clone());
                additions.entries.push(entry);
                additions.holds.push(Holds {
                    line,
                    siblings,
                    group,
                });
            }
            None => {
                additions.dropped.insert(line);
                additions.dropped.extend(siblings);
            }
        }
    }

    /// Append `additions`. A wider window preserves unshown results it did not take again.
    /// A changed ranking discards them.
    pub(crate) fn commit(&mut self, mut additions: Additions<E>) {
        let mut unshown = Vec::new();
        if let Some((seen, groups)) = additions.reopened.take() {
            self.seen = seen;
            self.seen_groups = groups;
            if additions.discard_unshown {
                self.holds.truncate(self.shown);
                self.entries.truncate(self.shown);
            } else {
                let holds = self.holds.split_off(self.shown);
                unshown = self
                    .entries
                    .split_off(self.shown)
                    .into_iter()
                    .zip(holds)
                    .collect();
            }
        }
        unshown.retain(|(_, holds)| additions.leaves(holds));
        self.entries.extend(additions.entries);
        self.holds.extend(additions.holds);
        self.seen.extend(additions.seen);
        self.seen_groups.extend(additions.groups);
        self.dropped.extend(additions.dropped);
        for (entry, holds) in unshown {
            self.seen.insert(holds.line.clone());
            self.seen.extend(holds.siblings.iter().cloned());
            self.seen_groups.extend(holds.group.clone());
            self.entries.push(entry);
            self.holds.push(holds);
        }
    }
}

/// A kept session, with when a page was last asked of it and what it holds.
struct Kept<T> {
    used: Instant,
    bytes: usize,
    session: Arc<Mutex<T>>,
}

impl<T> Kept<T> {
    fn expired(&self) -> bool {
        self.used.elapsed() > SESSION_TTL
    }

    fn idle(&self) -> bool {
        Arc::strong_count(&self.session) == 1
    }
}

struct Store<T> {
    /// Most recently used first.
    sessions: LruCache<SessionKey, Kept<T>>,
    /// Result lists ended, by id, with the ticket that ended each.
    ended: LruCache<String, u64>,
    /// The latest ticket of an end `ended` no longer holds.
    forgotten: u64,
    tickets: u64,
}

/// The sessions kept, by key, most recently used first.
pub(crate) struct SemanticSessions<T> {
    store: Mutex<Store<T>>,
    epoch: AtomicU64,
    /// How many expansions searches ran.
    #[cfg(test)]
    pub(crate) expansions: AtomicU64,
    /// How many lexical candidates searches hydrated.
    #[cfg(test)]
    pub(crate) hydrated: AtomicU64,
}

impl<T> Default for SemanticSessions<T> {
    fn default() -> Self {
        Self {
            store: Mutex::new(Store {
                sessions: LruCache::new(
                    NonZeroUsize::new(SESSION_CAPACITY).expect("the cache holds sessions"),
                ),
                ended: LruCache::new(NonZeroUsize::new(ENDED).expect("ends are remembered")),
                forgotten: 0,
                tickets: 0,
            }),
            epoch: AtomicU64::new(0),
            #[cfg(test)]
            expansions: AtomicU64::new(0),
            #[cfg(test)]
            hydrated: AtomicU64::new(0),
        }
    }
}

impl<T> SemanticSessions<T> {
    fn store(&self) -> std::sync::MutexGuard<'_, Store<T>> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Forget every session: what they were computed from has changed. A search still
    /// running keeps its session under the old epoch, where nothing looks it up again.
    pub(crate) fn invalidate(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.store().sessions.clear();
    }

    /// Release expired sessions without restarting a search the user is continuing.
    pub(crate) fn prune_expired(&self) {
        let mut store = self.store();
        let expired: Vec<_> = store
            .sessions
            .iter()
            .filter(|(_, kept)| kept.expired() && kept.idle())
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            store.sessions.pop(&key);
        }
    }

    /// What a search takes before it looks its session up, and hands [`Self::put`]: a result
    /// list ended after it is not kept again.
    pub(crate) fn ticket(&self) -> u64 {
        self.store().tickets
    }

    /// The session kept under `key`, unless it has expired. Idle sessions no request can
    /// reach again, expired or of other index contents, go on the way.
    pub(crate) fn get(&self, key: &SessionKey) -> Option<Arc<Mutex<T>>> {
        let mut store = self.store();
        let dead: Vec<_> = store
            .sessions
            .iter()
            .filter(|(kept_key, kept)| {
                *kept_key != key
                    && kept.idle()
                    && (kept.expired() || kept_key.index_content != key.index_content)
            })
            .map(|(kept_key, _)| kept_key.clone())
            .collect();
        for kept_key in dead {
            store.sessions.pop(&kept_key);
        }
        if store.sessions.peek(key)?.expired() {
            store.sessions.pop(key);
            return None;
        }
        let kept = store.sessions.get_mut(key)?;
        kept.used = Instant::now();
        Some(Arc::clone(&kept.session))
    }

    /// Keep `session`, which holds about `bytes`, under `key`, unless its result list was
    /// ended after `ticket`. Sessions of other index contents go: each holds a searcher, and
    /// with it segments the index has let go of. Past [`SESSION_BYTES`] the least recently
    /// used others go too; their next page restarts.
    pub(crate) fn put(&self, key: SessionKey, session: Arc<Mutex<T>>, bytes: usize, ticket: u64) {
        let mut store = self.store();
        if let Some(id) = &key.pagination_session_id {
            // Past what `ended` remembers, a page as old as a forgotten end may be ended.
            if store.forgotten > ticket || store.ended.peek(id).is_some_and(|&ended| ended > ticket)
            {
                return;
            }
        }
        let old: Vec<SessionKey> = store
            .sessions
            .iter()
            .filter(|(kept, entry)| kept.index_content != key.index_content || entry.expired())
            .map(|(kept, _)| kept.clone())
            .collect();
        for kept in old {
            store.sessions.pop(&kept);
        }
        store.sessions.put(
            key.clone(),
            Kept {
                used: Instant::now(),
                bytes,
                session,
            },
        );
        while store
            .sessions
            .iter()
            .map(|(_, kept)| kept.bytes)
            .sum::<usize>()
            > SESSION_BYTES
        {
            let Some(oldest) = store
                .sessions
                .iter()
                .rev()
                .map(|(kept, _)| kept)
                .find(|kept| **kept != key)
                .cloned()
            else {
                break;
            };
            store.sessions.pop(&oldest);
        }
    }

    /// Forget the sessions of result list `id`, and keep none a page still running puts.
    /// Expired idle sessions go too.
    pub(crate) fn end(&self, id: &str) {
        let mut store = self.store();
        store.tickets += 1;
        let ticket = store.tickets;
        if let Some((evicted, at)) = store.ended.push(id.to_string(), ticket) {
            if evicted != id {
                store.forgotten = store.forgotten.max(at);
            }
        }
        let ended: Vec<_> = store
            .sessions
            .iter()
            .filter(|(key, kept)| {
                key.pagination_session_id.as_deref() == Some(id) || (kept.expired() && kept.idle())
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in ended {
            store.sessions.pop(&key);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.store().sessions.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.store()
            .sessions
            .iter()
            .map(|(_, kept)| kept.bytes)
            .sum()
    }

    #[cfg(all(test, feature = "semantic-mock", not(feature = "semantic-onnx")))]
    pub(crate) fn expire_for_test(&self) {
        for (_, kept) in self.store().sessions.iter_mut() {
            kept.used = Instant::now() - SESSION_TTL - Duration::from_secs(1);
        }
    }
}

/// Points a test can hook in an expansion, from the thread that runs the search.
#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce() + Send>;

    thread_local! {
        static LEXICAL_PHASE: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static SEMANTIC_HALF: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static FRESH_CANDIDATES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Hydrate every expansion's candidates afresh on this thread, as before they were reused.
    #[cfg_attr(
        not(all(feature = "semantic-mock", not(feature = "semantic-onnx"))),
        allow(dead_code)
    )]
    pub(crate) fn set_fresh_candidates(fresh: bool) {
        FRESH_CANDIDATES.set(fresh);
    }

    pub(crate) fn fresh_candidates() -> bool {
        FRESH_CANDIDATES.get()
    }

    /// Run `hook` on the lexical thread of the next expansion this thread starts, or in its
    /// lexical fallback, with the search's cancellation entered.
    #[cfg_attr(
        not(all(feature = "semantic-mock", not(feature = "semantic-onnx"))),
        allow(dead_code)
    )]
    pub(crate) fn on_lexical_phase(hook: impl FnOnce() + Send + 'static) {
        LEXICAL_PHASE.set(Some(Box::new(hook)));
    }

    pub(crate) fn take_lexical_phase() -> Option<Hook> {
        LEXICAL_PHASE.take()
    }

    /// Run `hook` once the semantic half of this thread's next expansion is done, before it
    /// joins the lexical phase.
    #[cfg_attr(
        not(all(feature = "semantic-mock", not(feature = "semantic-onnx"))),
        allow(dead_code)
    )]
    pub(crate) fn on_semantic_half(hook: impl FnOnce() + Send + 'static) {
        SEMANTIC_HALF.set(Some(Box::new(hook)));
    }

    pub(crate) fn after_semantic_half() {
        if let Some(hook) = SEMANTIC_HALF.take() {
            hook();
        }
    }
}

/// Invalidates `sessions` when dropped: at the end of a call that changes the semantic
/// session, whether it succeeded or not, so no search keeps a page computed before it.
pub(crate) struct InvalidateOnDrop<'a, T>(pub(crate) &'a SemanticSessions<T>);

impl<T> Drop for InvalidateOnDrop<'_, T> {
    fn drop(&mut self) {
        self.0.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::schema::Schema;
    use tantivy::Index;

    fn searcher() -> Searcher {
        let index = Index::create_in_ram(Schema::builder().build());
        index.reader().unwrap().searcher()
    }

    fn key(index_content: u64) -> SessionKey {
        SessionKey {
            pagination_session_id: None,
            query: "שבת".to_string(),
            facets: Vec::new(),
            options: String::new(),
            index_content,
            library_generation: Default::default(),
            vectors_generation: None,
            epoch: 0,
        }
    }

    fn line(id: u64) -> LineKey {
        ("/book".to_string(), id)
    }

    type Session = SemanticSession<u64, ()>;

    fn expire<T>(sessions: &SemanticSessions<T>) {
        for (_, kept) in sessions.store().sessions.iter_mut() {
            kept.used = Instant::now() - SESSION_TTL - Duration::from_secs(1);
        }
    }

    fn queried(n: u32) -> SessionKey {
        let mut kept = key(1);
        kept.query = n.to_string();
        kept
    }

    /// A line, a line grouped under another and a group are each shown once, whichever
    /// expansion found them; nothing is appended before the commit.
    #[test]
    fn a_line_or_a_group_already_taken_is_not_taken_again() {
        let mut session = Session::new(searcher(), ());
        let mut first = Additions::default();
        let group = GroupKey::Section("/book".to_string(), 7);
        assert!(session.admits(&first, &line(1), Some(&group)));
        Session::take(
            &mut first,
            line(1),
            &[line(2)],
            Some(group.clone()),
            Some(1),
        );
        assert!(!session.admits(&first, &line(2), None), "a sibling shown");
        assert!(!session.admits(&first, &line(3), Some(&group)), "its group");
        Session::take(&mut first, line(4), &[], None, None);
        assert!(!session.admits(&first, &line(4), None), "a stale line");
        assert_eq!(session.len(), 0);
        session.commit(first);
        assert_eq!(session.page(0, 10), [1]);

        let second = Additions::default();
        assert!(!session.admits(&second, &line(1), None));
        assert!(!session.admits(&second, &line(5), Some(&group)));
        assert!(session.admits(&second, &line(5), None));
        assert_eq!(session.page(1, 10), [] as [u64; 0]);
        assert_eq!(session.page(5, 10), [] as [u64; 0]);
    }

    /// The results after the last shown are ranked again by the next expansion: those it
    /// takes move to its order, the rest follow, one whose sibling it took goes, and a shown
    /// result never moves.
    #[test]
    fn results_nobody_was_shown_are_ranked_again() {
        let mut session = Session::new(searcher(), ());
        let mut first = Additions::default();
        for id in 1..=3 {
            Session::take(&mut first, line(id), &[], None, Some(id));
        }
        Session::take(&mut first, line(4), &[line(6)], None, Some(4));
        Session::take(&mut first, line(7), &[], None, Some(7));
        session.commit(first);
        session.show(0, 2);
        session.show(10, 2);
        assert_eq!(session.page(0, 10), [1, 2, 3, 4, 7]);

        let cancelled = session.reopen();
        drop(cancelled);
        assert_eq!(session.page(0, 10), [1, 2, 3, 4, 7], "nothing committed");

        let mut wider = session.reopen();
        assert!(!session.admits(&wider, &line(2), None), "shown");
        assert!(session.admits(&wider, &line(3), None), "never shown");
        assert_eq!(session.len_with(&wider), 5);
        Session::take(&mut wider, line(5), &[], None, Some(5));
        Session::take(&mut wider, line(3), &[], None, Some(3));
        Session::take(&mut wider, line(6), &[], None, Some(6));
        assert!(!session.admits(&wider, &line(3), None));
        assert_eq!(session.len_with(&wider), 6, "4 goes with its sibling");
        session.commit(wider);
        assert_eq!(session.page(0, 10), [1, 2, 5, 3, 6, 7]);

        session.show(2, 2);
        let mut again = session.reopen();
        assert!(!session.admits(&again, &line(3), None), "shown");
        assert!(session.admits(&again, &line(4), None), "no result holds it");
        assert!(session.admits(&again, &line(7), None));
        Session::take(&mut again, line(8), &[], None, Some(8));
        session.commit(again);
        assert_eq!(session.page(0, 10), [1, 2, 5, 3, 8, 6, 7]);

        session.show(0, 10);
        assert!(session.reopen().reopened.is_none(), "all shown");
    }

    /// A session of other index contents is let go once one of the new contents is kept,
    /// and invalidation forgets them all and moves the epoch.
    #[test]
    fn another_generation_or_an_invalidation_lets_sessions_go() {
        let sessions = SemanticSessions::<u32>::default();
        sessions.put(key(1), Arc::new(Mutex::new(1)), 0, 0);
        let mut other_query = key(1);
        other_query.query = "תפילין".to_string();
        sessions.put(other_query.clone(), Arc::new(Mutex::new(2)), 0, 0);
        assert_eq!(sessions.len(), 2);
        assert!(sessions.get(&key(1)).is_some());

        sessions.put(key(2), Arc::new(Mutex::new(3)), 0, 0);
        assert_eq!(sessions.len(), 1);
        assert!(sessions.get(&key(1)).is_none());
        assert!(sessions.get(&other_query).is_none());

        let epoch = sessions.epoch();
        drop(InvalidateOnDrop(&sessions));
        assert_eq!(sessions.epoch(), epoch + 1);
        assert_eq!(sessions.len(), 0);
    }

    #[test]
    fn at_most_the_capacity_is_kept() {
        let sessions = SemanticSessions::<u32>::default();
        for n in 0..(SESSION_CAPACITY as u32 + 2) {
            let mut kept = key(1);
            kept.query = n.to_string();
            sessions.put(kept, Arc::new(Mutex::new(n)), 0, 0);
        }
        assert_eq!(sessions.len(), SESSION_CAPACITY);
    }
    #[test]
    fn memory_pressure_keeps_current_sessions_and_their_epoch() {
        let sessions = SemanticSessions::<u32>::default();
        sessions.put(key(1), Arc::new(Mutex::new(7)), 0, 0);
        let epoch = sessions.epoch();
        sessions.prune_expired();
        assert_eq!(*sessions.get(&key(1)).unwrap().lock().unwrap(), 7);
        assert_eq!(sessions.epoch(), epoch);
        expire(&sessions);
        sessions.prune_expired();
        assert_eq!(sessions.len(), 0);
        assert_eq!(sessions.epoch(), epoch);
    }

    /// Past the byte budget the least recently used others go, the session just kept never,
    /// even alone above it; what stays keeps its pages.
    #[test]
    fn the_byte_budget_lets_the_oldest_others_go() {
        let sessions = SemanticSessions::<u32>::default();
        let third = SESSION_BYTES / 3;
        for n in 0..3 {
            sessions.put(queried(n), Arc::new(Mutex::new(n)), third, 0);
        }
        assert_eq!(sessions.len(), 3);
        assert!(sessions.get(&queried(0)).is_some(), "now the most recent");
        sessions.put(queried(3), Arc::new(Mutex::new(3)), third, 0);
        assert!(
            sessions.get(&queried(1)).is_none(),
            "the least recently used"
        );
        assert_eq!(*sessions.get(&queried(0)).unwrap().lock().unwrap(), 0);
        assert!(sessions.total_bytes() <= SESSION_BYTES);

        sessions.put(queried(4), Arc::new(Mutex::new(4)), SESSION_BYTES * 2, 0);
        assert_eq!(sessions.len(), 1);
        assert_eq!(*sessions.get(&queried(4)).unwrap().lock().unwrap(), 4);
    }

    /// An ended list's sessions go, a page of it that started before the end is not kept,
    /// one that started after it is, and other lists are untouched.
    #[test]
    fn an_ended_list_is_not_kept_by_a_page_still_running() {
        let sessions = SemanticSessions::<u32>::default();
        let list = |id: &str, n: u32| SessionKey {
            pagination_session_id: Some(id.to_string()),
            ..queried(n)
        };
        sessions.put(list("a", 0), Arc::new(Mutex::new(0)), 0, sessions.ticket());
        sessions.put(list("a", 1), Arc::new(Mutex::new(1)), 0, sessions.ticket());
        sessions.put(list("b", 2), Arc::new(Mutex::new(2)), 0, sessions.ticket());
        let running = sessions.ticket();
        sessions.end("a");
        assert_eq!(sessions.len(), 1);
        assert!(sessions.get(&list("b", 2)).is_some());
        sessions.put(list("a", 0), Arc::new(Mutex::new(0)), 0, running);
        assert!(
            sessions.get(&list("a", 0)).is_none(),
            "a page from before the end"
        );
        sessions.put(list("a", 0), Arc::new(Mutex::new(0)), 0, sessions.ticket());
        assert!(sessions.get(&list("a", 0)).is_some(), "a search after it");
        sessions.end("missing");
        assert_eq!(sessions.len(), 2);

        let running = sessions.ticket();
        for n in 0..=ENDED {
            sessions.end(&format!("other {n}"));
        }
        sessions.put(list("a", 3), Arc::new(Mutex::new(3)), 0, running);
        assert!(
            sessions.get(&list("a", 3)).is_none(),
            "its end may be forgotten"
        );
        sessions.put(list("a", 3), Arc::new(Mutex::new(3)), 0, sessions.ticket());
        assert!(sessions.get(&list("a", 3)).is_some());
    }

    /// A lookup lets go of idle sessions nothing can reach: expired, or of other contents.
    /// One in use stays until its search puts it back.
    #[test]
    fn a_lookup_lets_unreachable_idle_sessions_go() {
        let sessions = SemanticSessions::<u32>::default();
        sessions.put(queried(0), Arc::new(Mutex::new(0)), 0, 0);
        sessions.put(queried(1), Arc::new(Mutex::new(1)), 0, 0);
        let in_use = sessions.get(&queried(1)).unwrap();
        expire(&sessions);
        assert!(sessions.get(&queried(2)).is_none());
        assert_eq!(sessions.len(), 1, "the idle expired session went");
        drop(in_use);
        sessions.put(queried(1), Arc::new(Mutex::new(1)), 0, 0);
        let mut newer = queried(3);
        newer.index_content = 2;
        assert!(sessions.get(&newer).is_none());
        assert_eq!(sessions.len(), 0, "another content's idle session went");
    }
}
