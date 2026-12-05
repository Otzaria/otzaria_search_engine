//! Whole-term automata over the term dictionary, built as `regex-automata`
//! dense DFAs and shared through one process-wide cache.
//!
//! A pattern accepts a dictionary term when the *whole* term matches — the
//! contract of `tantivy_fst::Regex`, whose syntax restrictions are mirrored
//! here (no look-around, no lazy repetition, no byte classes) so a pattern
//! fails or succeeds exactly as it did there. The DFA is anchored and uses
//! `MatchKind::All`, so a term is accepted iff any of its branches matches
//! it in full, and the accepting state names every branch that matched —
//! which is what lets one DFA over all branches still rank terms by branch.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::quote_expansion::{is_quote, QuoteTransparent};
use lru::LruCache;
use once_cell::sync::Lazy;
use regex_automata::dfa::{dense, Automaton as _, StartKind};
use regex_automata::nfa::thompson::{self, WhichCaptures};
use regex_automata::util::primitives::StateID;
use regex_automata::util::start;
use regex_automata::{Anchored, MatchKind};
use regex_syntax::hir::{Class, Hir, HirKind};
use tantivy::postings::TermInfo;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, InvertedIndexReader, TERMINATED};

/// Size of the compiled NFA — the instruction budget `tantivy_fst::Regex`
/// enforced (10 MiB).
const NFA_SIZE_LIMIT: usize = 10 << 20;
/// Memory of one finished DFA. Byte classes keep a state far below the
/// 4 KiB it took in tantivy-fst, so this admits much more than its old
/// 8 192-state cap while still bounding a hostile pattern.
const DFA_SIZE_LIMIT: usize = 32 << 20;
/// Working memory of determinization.
const DETERMINIZE_SIZE_LIMIT: usize = 64 << 20;
/// Cache bounds: entry count and the summed DFA memory.
const CACHE_ENTRIES: usize = 256;
const CACHE_BYTES: usize = 96 << 20;

/// One anchored dense DFA over a contiguous range of branches.
pub(crate) struct TermDfa {
    dfa: dense::DFA<Vec<u32>>,
    start: StateID,
    /// Global index of this DFA's pattern 0.
    pub(crate) first_branch: usize,
    /// Source patterns for priority-first collection when the combined scan hits its cap.
    /// Also part of `Debug`: the page cache keys queries by it.
    pub(crate) branches: Vec<String>,
}

impl std::fmt::Debug for TermDfa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermDfa")
            .field("patterns", &self.dfa.pattern_len())
            .field("first_branch", &self.first_branch)
            .field("branches", &self.branches)
            .finish()
    }
}

impl TermDfa {
    fn new(
        dfa: dense::DFA<Vec<u32>>,
        first_branch: usize,
        branches: &[String],
    ) -> Result<Self, String> {
        let start = dfa
            .start_state(&start::Config::new().anchored(Anchored::Yes))
            .map_err(|e| format!("DFA start state: {e}"))?;
        Ok(Self {
            dfa,
            start,
            first_branch,
            branches: branches.to_vec(),
        })
    }

    pub(crate) fn memory_usage(&self) -> usize {
        self.dfa.memory_usage()
            + self.branches.capacity() * std::mem::size_of::<String>()
            + self.branches.iter().map(String::capacity).sum::<usize>()
    }

    /// The lowest global branch index that accepts `term` in full.
    pub(crate) fn matched_branch(&self, term: &[u8]) -> Option<usize> {
        let mut state = self.start;
        for &byte in term {
            state = self.dfa.next_state(state, byte);
            if self.dfa.is_dead_state(state) {
                return None;
            }
        }
        let end = self.dfa.next_eoi_state(state);
        if !self.dfa.is_match_state(end) {
            return None;
        }
        (0..self.dfa.match_len(end))
            .map(|i| self.dfa.match_pattern(end, i).as_usize())
            .min()
            .map(|pattern| self.first_branch + pattern)
    }

    pub(crate) fn branch_count(&self) -> usize {
        self.dfa.pattern_len()
    }
}

impl tantivy_fst::Automaton for TermDfa {
    type State = StateID;

    #[inline]
    fn start(&self) -> StateID {
        self.start
    }

    #[inline]
    fn is_match(&self, state: &StateID) -> bool {
        // Dense DFAs report a match one transition late: the end-of-input
        // transition decides whether the bytes so far form a whole match.
        self.dfa.is_match_state(self.dfa.next_eoi_state(*state))
    }

    #[inline]
    fn can_match(&self, state: &StateID) -> bool {
        !self.dfa.is_dead_state(*state)
    }

    #[inline]
    fn accept(&self, state: &StateID, byte: u8) -> StateID {
        self.dfa.next_state(*state, byte)
    }
}

/// The automata of one branch list, in branch order. Usually a single DFA;
/// a list whose union outgrows the size limits is split into several.
#[derive(Debug)]
pub(crate) struct TermAutomata {
    pub(crate) parts: Vec<Arc<TermDfa>>,
}

impl TermAutomata {
    fn memory_usage(&self) -> usize {
        self.parts.iter().map(|p| p.memory_usage()).sum()
    }

    /// The single DFA of an unsplit list (always the case for one branch).
    pub(crate) fn single(&self) -> Option<&Arc<TermDfa>> {
        match self.parts.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }
}

type CacheValue = Result<Arc<TermAutomata>, String>;

struct Cache {
    entries: LruCache<Vec<String>, CacheValue>,
    bytes: usize,
}

/// Keyed by the branch list alone: a DFA does not depend on the field it
/// scans, so one entry serves the plain and the vocalized dictionary alike.
static CACHE: Lazy<Mutex<Cache>> = Lazy::new(|| {
    Mutex::new(Cache {
        entries: LruCache::unbounded(),
        bytes: 0,
    })
});

thread_local! {
    static BUILDS: Cell<u64> = const { Cell::new(0) };
}

/// DFA builds run by this thread (test hook for the cache).
#[cfg(test)]
pub(crate) fn builds_on_this_thread() -> u64 {
    BUILDS.with(Cell::get)
}

fn cached_bytes(value: &CacheValue) -> usize {
    value.as_ref().map_or(0, |a| a.memory_usage())
}

/// Compiles `branches` (each a whole-term pattern) into automata, served
/// from the shared cache. Failures are cached too, so a pattern over the
/// size limits is not rebuilt by every search, count, page and highlight
/// call behind one user search. Builds run outside the lock.
pub(crate) fn compile_branches(branches: &[String]) -> Result<Arc<TermAutomata>, String> {
    if let Some(hit) = CACHE.lock().unwrap().entries.get(branches) {
        return hit.clone();
    }
    let value = build_branches(branches).map(Arc::new);
    let bytes = cached_bytes(&value);
    let mut cache = CACHE.lock().unwrap();
    if let Some(old) = cache.entries.put(branches.to_vec(), value.clone()) {
        cache.bytes -= cached_bytes(&old);
    }
    cache.bytes += bytes;
    while cache.entries.len() > CACHE_ENTRIES
        || (cache.bytes > CACHE_BYTES && cache.entries.len() > 1)
    {
        match cache.entries.pop_lru() {
            Some((_, old)) => cache.bytes -= cached_bytes(&old),
            None => break,
        }
    }
    value
}

/// One DFA for `pattern` (no splitting), cached like [`compile_branches`].
pub(crate) fn compile_pattern(pattern: &str) -> Result<Arc<TermDfa>, String> {
    let automata = compile_branches(std::slice::from_ref(&pattern.to_string()))?;
    Ok(automata
        .single()
        .expect("a single branch compiles to a single DFA")
        .clone())
}

/// [`compile_branches`] without the cache (cost measurements).
#[cfg(test)]
pub(crate) fn build_uncached(branches: &[String]) -> Result<TermAutomata, String> {
    build_branches(branches)
}

/// One DFA per branch, as a list too big for one DFA would be split.
#[cfg(test)]
pub(crate) fn build_split(branches: &[String]) -> Result<TermAutomata, String> {
    let parts = branches
        .iter()
        .enumerate()
        .map(|(i, branch)| {
            let dfa = build_dfa(&[parse(branch)?])?;
            Ok(Arc::new(TermDfa::new(
                dfa,
                i,
                std::slice::from_ref(branch),
            )?))
        })
        .collect::<Result<_, String>>()?;
    Ok(TermAutomata { parts })
}

fn build_branches(branches: &[String]) -> Result<TermAutomata, String> {
    BUILDS.with(|c| c.set(c.get() + 1));
    let hirs: Vec<Hir> = branches
        .iter()
        .map(|b| parse(b))
        .collect::<Result<_, _>>()?;
    let mut parts = Vec::new();
    build_range(&hirs, branches, 0, &mut parts)?;
    Ok(TermAutomata { parts })
}

/// Builds `hirs` as one DFA, halving the range while the union is too big.
fn build_range(
    hirs: &[Hir],
    branches: &[String],
    first: usize,
    parts: &mut Vec<Arc<TermDfa>>,
) -> Result<(), String> {
    match build_dfa(hirs) {
        Ok(dfa) => {
            parts.push(Arc::new(TermDfa::new(dfa, first, branches)?));
            Ok(())
        }
        Err(e) if hirs.len() > 1 => {
            log::debug!(
                "union of {} branches does not fit one DFA ({e}); splitting",
                hirs.len()
            );
            let mid = hirs.len() / 2;
            build_range(&hirs[..mid], &branches[..mid], first, parts)?;
            build_range(&hirs[mid..], &branches[mid..], first + mid, parts)
        }
        Err(e) => Err(e),
    }
}

fn build_dfa(hirs: &[Hir]) -> Result<dense::DFA<Vec<u32>>, String> {
    let nfa = thompson::Compiler::new()
        .configure(
            thompson::Config::new()
                .nfa_size_limit(Some(NFA_SIZE_LIMIT))
                .which_captures(WhichCaptures::None),
        )
        .build_many_from_hir(hirs)
        .map_err(|e| format!("regex too large: {e}"))?;
    dense::Builder::new()
        .configure(
            dense::Config::new()
                .match_kind(MatchKind::All)
                .start_kind(StartKind::Anchored)
                .minimize(false)
                .dfa_size_limit(Some(DFA_SIZE_LIMIT))
                .determinize_size_limit(Some(DETERMINIZE_SIZE_LIMIT)),
        )
        .build_from_nfa(&nfa)
        .map_err(|e| format!("regex DFA too large: {e}"))
}

/// Parses with the same parser settings `tantivy_fst::Regex` used and
/// rejects the constructs it rejected.
fn parse(pattern: &str) -> Result<Hir, String> {
    let hir = regex_syntax::Parser::new()
        .parse(pattern)
        .map_err(|e| format!("invalid regex: {e}"))?;
    check_supported(&hir)?;
    Ok(hir)
}

fn check_supported(hir: &Hir) -> Result<(), String> {
    match hir.kind() {
        HirKind::Look(_) => Err("empty-width assertions are not supported in term regexes".into()),
        HirKind::Class(Class::Bytes(_)) => {
            Err("byte classes are not supported in term regexes".into())
        }
        HirKind::Repetition(rep) if !rep.greedy => {
            Err("lazy repetition is not supported in term regexes".into())
        }
        HirKind::Repetition(rep) => check_supported(&rep.sub),
        HirKind::Capture(cap) => check_supported(&cap.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => {
            subs.iter().try_for_each(check_supported)
        }
        HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) => Ok(()),
    }
}

/// A dictionary term matched for one query word: the lowest branch that
/// accepts it (extra automata rank after every branch) and its document
/// frequency summed over the segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RankedTerm {
    pub(crate) term: String,
    pub(crate) branch: usize,
    pub(crate) doc_freq: u64,
}

/// One segment scan's hits, packed: the matched terms back to back in one
/// string and a fixed-size record per hit, instead of a `String` per hit.
#[derive(Default)]
struct ScanHits {
    text: String,
    hits: Vec<Hit>,
}

struct Hit {
    end: usize,
    branch: u32,
    doc_freq: u32,
}

impl ScanHits {
    fn push(&mut self, term: &str, branch: usize, doc_freq: u32) {
        self.text.push_str(term);
        self.hits.push(Hit {
            end: self.text.len(),
            // Branches are patterns held in memory: never 2^32 of them.
            branch: u32::try_from(branch).expect("branch index fits u32"),
            doc_freq,
        });
    }

    fn iter(&self) -> impl Iterator<Item = (&str, usize, u32)> + '_ {
        let mut start = 0;
        self.hits.iter().map(move |hit| {
            let term = &self.text[start..hit.end];
            start = hit.end;
            (term, hit.branch as usize, hit.doc_freq)
        })
    }

    fn heap_bytes(&self) -> usize {
        self.text.capacity() + self.hits.capacity() * std::mem::size_of::<Hit>()
    }
}

/// Distinct terms gathered so far: term → (lowest branch, summed doc_freq).
type TermUnion = HashMap<String, (usize, u64)>;

fn into_ranked(terms: TermUnion) -> Vec<RankedTerm> {
    terms
        .into_iter()
        .map(|(term, (branch, doc_freq))| RankedTerm {
            term,
            branch,
            doc_freq,
        })
        .collect()
}

/// Scan buffers one collection may hold at once. It bounds the fan-in (scans
/// in flight before their merge), never the result.
const SCAN_BUFFER_BUDGET: usize = 32 << 20;
/// Estimated bytes of one buffered hit: its 16 B record and a typical term.
const EST_HIT_BYTES: usize = 32;

/// Work of one collection, for tests and benchmarks.
#[derive(Debug, Default, Clone)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct CollectStats {
    /// Most fast-path scans in flight at once.
    pub(crate) lanes: usize,
    /// (source, segment) pairs, and how many of them the fast path scanned.
    pub(crate) pairs: usize,
    pub(crate) scans: usize,
    /// Dictionary terms the fast-path scans visited.
    pub(crate) visited: u64,
    /// Largest single scan buffer, in heap bytes.
    pub(crate) peak_scan_bytes: usize,
    /// The fast path overflowed and the ordered retry produced the result.
    pub(crate) retried: bool,
    pub(crate) retry_visited: u64,
}

/// State shared by the fast path's scan lanes.
#[derive(Default)]
struct FanIn {
    /// Raised once the result is certain to come from the retry (or on error).
    stop: AtomicBool,
    next: AtomicUsize,
    scans: AtomicUsize,
    visited: AtomicU64,
    peak_scan_bytes: AtomicUsize,
}

impl FanIn {
    fn finish_scan(&self, visited: usize, hits: &ScanHits) {
        self.visited.fetch_add(visited as u64, Ordering::Relaxed);
        self.peak_scan_bytes
            .fetch_max(hits.heap_bytes(), Ordering::Relaxed);
    }
}

/// Distinct terms gathered before ranking — a memory cap, far above any
/// collection budget a word is served with.
pub(crate) const COLLECT_CAP: usize = 50_000;

#[derive(Clone, Copy, Debug)]
pub(crate) enum ScanMode {
    Parallel,
    /// A duplicate computation must not yield to further competing requests.
    Inline,
}

/// Live documents admitted by a facet filter, in the same segment order as
/// the dictionaries being scanned. A wholly selected segment needs no postings
/// probes; an empty selection needs no dictionary scan at all.
pub(crate) enum SegmentTermScope {
    All,
    Documents(Vec<DocId>),
}

impl SegmentTermScope {
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Documents(docs) if docs.is_empty())
    }

    pub(crate) fn contains_term(
        &self,
        inverted: &InvertedIndexReader,
        info: &TermInfo,
        cancellation: &crate::lexical_cancellation::LexicalFlag,
    ) -> tantivy::Result<bool> {
        let Self::Documents(docs) = self else {
            return Ok(true);
        };
        if docs.is_empty() {
            return Ok(false);
        }
        let mut postings = inverted.read_postings_from_terminfo(info, IndexRecordOption::Basic)?;
        let mut doc = postings.doc();
        let mut cursor = 0;
        while doc != TERMINATED {
            cancellation.check_tantivy()?;
            cursor += docs[cursor..].partition_point(|allowed| *allowed < doc);
            let Some(&allowed) = docs.get(cursor) else {
                return Ok(false);
            };
            if doc == allowed {
                return Ok(true);
            }
            doc = postings.seek(allowed);
        }
        Ok(false)
    }
}

/// Every term `automata` (then each of `extra`) matches in `segments`,
/// ranked by branch, then length — the affix letters around the typed root
/// — then document frequency (descending). The caller selects scan parallelism; at most
/// `cap` distinct terms are gathered. The usual combined scan is fast; if it
/// reaches the cap before ranking, retry in branch order so newly added broad
/// branches cannot evict an earlier exact branch. The flag reports truncation.
pub(crate) fn collect_ranked<T>(
    segments: &[Arc<InvertedIndexReader>],
    automata: &TermAutomata,
    extra: &[T],
    cap: usize,
    mode: ScanMode,
) -> tantivy::Result<(Vec<RankedTerm>, bool)>
where
    T: tantivy_fst::Automaton + Sync,
    T::State: Clone,
{
    collect_ranked_in_scope(
        segments,
        automata,
        extra,
        cap,
        mode,
        None,
        &crate::lexical_cancellation::LexicalFlag::current(),
    )
}

/// Scope filtering precedes the served-term budget. The scan cap still bounds
/// dictionary work, including rejected terms, and still reports truncation.
/// Frequencies here cover the participating segments; a scoped caller must
/// restore global frequencies before applying a postings-cost budget.
pub(crate) fn collect_ranked_in_scope<T>(
    segments: &[Arc<InvertedIndexReader>],
    automata: &TermAutomata,
    extra: &[T],
    cap: usize,
    mode: ScanMode,
    scope: Option<&[SegmentTermScope]>,
    cancellation: &crate::lexical_cancellation::LexicalFlag,
) -> tantivy::Result<(Vec<RankedTerm>, bool)>
where
    T: tantivy_fst::Automaton + Sync,
    T::State: Clone,
{
    collect_ranked_in_scope_with_stats(
        segments,
        automata,
        extra,
        cap,
        mode,
        scope,
        cancellation,
        &mut CollectStats::default(),
    )
}

/// [`collect_ranked_in_scope`], reporting its work in `stats`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_ranked_in_scope_with_stats<T>(
    segments: &[Arc<InvertedIndexReader>],
    automata: &TermAutomata,
    extra: &[T],
    cap: usize,
    mode: ScanMode,
    scope: Option<&[SegmentTermScope]>,
    cancellation: &crate::lexical_cancellation::LexicalFlag,
    stats: &mut CollectStats,
) -> tantivy::Result<(Vec<RankedTerm>, bool)>
where
    T: tantivy_fst::Automaton + Sync,
    T::State: Clone,
{
    use rayon::prelude::*;

    cancellation.check_tantivy()?;
    debug_assert!(scope.is_none_or(|scope| scope.len() == segments.len()));
    let branches: usize = automata.parts.iter().map(|p| p.branch_count()).sum();
    let sources = automata.parts.len() + extra.len();
    let pairs: Vec<(usize, usize)> = (0..segments.len())
        .flat_map(|s| (0..sources).map(move |a| (a, s)))
        .collect();
    let fan_in = FanIn::default();
    let scan_pair = |&(source, segment): &(usize, usize)| {
        let inverted = &segments[segment];
        let scope = scope.map(|scope| &scope[segment]);
        if let Some(part) = automata.parts.get(source) {
            let single = (part.branch_count() == 1).then_some(part.first_branch);
            scan(
                inverted,
                part.as_ref(),
                cap,
                scope,
                cancellation,
                &fan_in,
                |term| single.or_else(|| quote_transparent_branch(part, term)),
            )
        } else {
            let branch = branches + (source - automata.parts.len());
            scan(
                inverted,
                &extra[source - automata.parts.len()],
                cap,
                scope,
                cancellation,
                &fan_in,
                |_| Some(branch),
            )
        }
    };
    // Unless capped, the union is order-independent (min branch, summed
    // doc_freq, then a total sort), so lanes may merge in any order. Each scan
    // merges as soon as it ends, so at most `lanes` buffers are ever held.
    let union = Mutex::new(TermUnion::new());
    let lane = || -> tantivy::Result<()> {
        while !fan_in.stop.load(Ordering::Relaxed) {
            let Some(pair) = pairs.get(fan_in.next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            fan_in.scans.fetch_add(1, Ordering::Relaxed);
            match scan_pair(pair) {
                Ok(Some(hits)) => {
                    if !absorb(&mut union.lock().unwrap(), &hits, cap) {
                        fan_in.stop.store(true, Ordering::Relaxed);
                    }
                }
                // Capped, or stopped by another lane: the retry decides. An IO
                // error in a skipped pair goes unreported if the retry fills the
                // cap before reaching it; intended (cancellation still propagates).
                Ok(None) => fan_in.stop.store(true, Ordering::Relaxed),
                Err(e) => {
                    fan_in.stop.store(true, Ordering::Relaxed);
                    return Err(e);
                }
            }
        }
        Ok(())
    };
    // Gate owners retain segment parallelism, including inside outer word tasks.
    // Only a contender computing independently must avoid further Rayon yields.
    let lanes = match mode {
        ScanMode::Inline => 1,
        ScanMode::Parallel => (SCAN_BUFFER_BUDGET / cap.saturating_mul(EST_HIT_BYTES).max(1))
            .clamp(2, rayon::current_num_threads().max(2)),
    };
    let result = match mode {
        ScanMode::Inline => lane(),
        ScanMode::Parallel => (0..lanes.min(pairs.len()))
            .into_par_iter()
            .try_for_each(|_| lane()),
    };
    *stats = CollectStats {
        lanes,
        pairs: pairs.len(),
        scans: fan_in.scans.load(Ordering::Relaxed),
        visited: fan_in.visited.load(Ordering::Relaxed),
        peak_scan_bytes: fan_in.peak_scan_bytes.load(Ordering::Relaxed),
        ..CollectStats::default()
    };
    result?;

    // A union DFA visits terms in dictionary order, not branch order. A
    // low-priority wildcard may fill the scan cap before a late-sorting exact
    // term. Only overflowing queries need the more expensive ordered retry.
    if fan_in.stop.into_inner() {
        drop(union);
        stats.retried = true;
        let ranked = collect_in_branch_order(
            segments,
            automata,
            extra,
            cap,
            scope,
            cancellation,
            &mut stats.retry_visited,
        )?;
        return Ok((sort_ranked(ranked), true));
    }
    let union = union.into_inner().unwrap();
    Ok((sort_ranked(into_ranked(union)), false))
}

/// Merges one finished scan into `terms`; false once they outgrow `cap`.
fn absorb(terms: &mut TermUnion, hits: &ScanHits, cap: usize) -> bool {
    for (term, branch, doc_freq) in hits.iter() {
        if let Some((lowest, total)) = terms.get_mut(term) {
            // Summed per source, so a term two sources accept in one segment
            // counts that segment twice (unlike the retry); kept as is.
            *total += u64::from(doc_freq);
            *lowest = (*lowest).min(branch);
        } else if terms.len() >= cap {
            return false;
        } else {
            terms.insert(term.to_owned(), (branch, u64::from(doc_freq)));
        }
    }
    true
}

/// Retry an overflowing union one branch at a time, with the same bounded
/// scans and cancellation checks. Earlier branches finish across every segment
/// before a later branch may consume a slot. Individual DFAs share the cache.
fn collect_in_branch_order<T>(
    segments: &[Arc<InvertedIndexReader>],
    automata: &TermAutomata,
    extra: &[T],
    cap: usize,
    scope: Option<&[SegmentTermScope]>,
    cancellation: &crate::lexical_cancellation::LexicalFlag,
    visited: &mut u64,
) -> tantivy::Result<Vec<RankedTerm>>
where
    T: tantivy_fst::Automaton + Sync,
    T::State: Clone,
{
    let mut terms = TermUnion::new();
    let mut branch = 0;
    for part in &automata.parts {
        for pattern in &part.branches {
            if terms.len() >= cap {
                return Ok(into_ranked(terms));
            }
            cancellation.check_tantivy()?;
            let dfa = compile_pattern(pattern).map_err(tantivy::TantivyError::InvalidArgument)?;
            collect_one_branch(
                segments,
                dfa.as_ref(),
                branch,
                cap,
                scope,
                cancellation,
                &mut terms,
                visited,
            )?;
            branch += 1;
        }
    }
    for automaton in extra {
        if terms.len() >= cap {
            break;
        }
        cancellation.check_tantivy()?;
        collect_one_branch(
            segments,
            automaton,
            branch,
            cap,
            scope,
            cancellation,
            &mut terms,
            visited,
        )?;
        branch += 1;
    }
    Ok(into_ranked(terms))
}

#[allow(clippy::too_many_arguments)]
fn collect_one_branch<A>(
    segments: &[Arc<InvertedIndexReader>],
    automaton: &A,
    branch: usize,
    cap: usize,
    scope: Option<&[SegmentTermScope]>,
    cancellation: &crate::lexical_cancellation::LexicalFlag,
    terms: &mut TermUnion,
    total_visited: &mut u64,
) -> tantivy::Result<()>
where
    A: tantivy_fst::Automaton + Sync,
    A::State: Clone,
{
    // Stream each segment directly into the bounded set. Unlike the fast
    // parallel union scan, the retry does not retain per-segment hit buffers.
    for (segment, inverted) in segments.iter().enumerate() {
        let scope = scope.map(|scope| &scope[segment]);
        if scope.is_some_and(SegmentTermScope::is_empty) {
            continue;
        }
        let mut stream = inverted
            .terms()
            .search(QuoteTransparent::new(automaton))
            .into_stream()?;
        let mut visited = 0;
        while stream.advance() {
            cancellation.check_tantivy()?;
            if visited >= cap {
                break;
            }
            visited += 1;
            *total_visited += 1;
            let Ok(term) = std::str::from_utf8(stream.key()) else {
                continue;
            };
            if let Some(scope) = scope {
                if !scope.contains_term(inverted, stream.value(), cancellation)? {
                    continue;
                }
            }
            if let Some((first_branch, doc_freq)) = terms.get_mut(term) {
                // A term accepted by multiple branches already has its
                // complete frequency from the first branch's segment scans.
                if *first_branch == branch {
                    *doc_freq += u64::from(stream.value().doc_freq);
                }
            } else if terms.len() < cap {
                terms.insert(
                    term.to_owned(),
                    (branch, u64::from(stream.value().doc_freq)),
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn sort_ranked(ranked: Vec<RankedTerm>) -> Vec<RankedTerm> {
    let mut keyed: Vec<(usize, RankedTerm)> = ranked
        .into_iter()
        .map(|t| (t.term.chars().count(), t))
        .collect();
    keyed.sort_unstable_by(|(a_len, a), (b_len, b)| {
        (a.branch, a_len, std::cmp::Reverse(a.doc_freq), &a.term).cmp(&(
            b.branch,
            b_len,
            std::cmp::Reverse(b.doc_freq),
            &b.term,
        ))
    });
    keyed.into_iter().map(|(_, t)| t).collect()
}

/// The branch [`TermDfa::matched_branch`] gives `term` as written or without its
/// quotes (the scan is quote-transparent), the lower of the two.
pub(crate) fn quote_transparent_branch(part: &TermDfa, term: &[u8]) -> Option<usize> {
    let written = part.matched_branch(term);
    if !term.iter().copied().any(is_quote) {
        return written;
    }
    let bare: Vec<u8> = term.iter().copied().filter(|&b| !is_quote(b)).collect();
    let bare = (!bare.is_empty())
        .then(|| part.matched_branch(&bare))
        .flatten();
    match (written, bare) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// A finished scan's hits; `None` when the cap cut it or `fan_in` was stopped.
fn scan<A>(
    inverted: &InvertedIndexReader,
    automaton: &A,
    cap: usize,
    scope: Option<&SegmentTermScope>,
    cancellation: &crate::lexical_cancellation::LexicalFlag,
    fan_in: &FanIn,
    branch_of: impl Fn(&[u8]) -> Option<usize>,
) -> tantivy::Result<Option<ScanHits>>
where
    A: tantivy_fst::Automaton,
    A::State: Clone,
{
    let mut hits = ScanHits::default();
    if scope.is_some_and(SegmentTermScope::is_empty) {
        return Ok(Some(hits));
    }
    let mut stream = inverted
        .terms()
        .search(QuoteTransparent::new(automaton))
        .into_stream()?;
    let mut visited = 0;
    let complete = loop {
        if !stream.advance() {
            break true;
        }
        cancellation.check_tantivy()?;
        if visited >= cap || fan_in.stop.load(Ordering::Relaxed) {
            break false;
        }
        visited += 1;
        let key = stream.key();
        if let (Ok(term), Some(branch)) = (std::str::from_utf8(key), branch_of(key)) {
            if let Some(scope) = scope {
                if !scope.contains_term(inverted, stream.value(), cancellation)? {
                    continue;
                }
            }
            hits.push(term, branch, stream.value().doc_freq);
        }
    };
    fan_in.finish_scan(visited, &hits);
    Ok(complete.then_some(hits))
}

/// The ranked prefix a word is served with: terms are taken in rank order
/// until `max_terms` terms or `postings_budget` summed document frequency
/// is reached (the term that reaches a budget is kept). `truncated` when a
/// budget or the collection cap dropped any matching term.
pub(crate) fn within_budgets(
    ranked: Vec<RankedTerm>,
    capped: bool,
    max_terms: usize,
    postings_budget: u64,
) -> (Vec<RankedTerm>, bool) {
    let total = ranked.len();
    let mut kept = Vec::with_capacity(total.min(max_terms.max(1)));
    let mut cost = 0u64;
    for term in ranked {
        cost = cost.saturating_add(term.doc_freq);
        kept.push(term);
        if kept.len() >= max_terms || cost >= postings_budget {
            break;
        }
    }
    let truncated = capped || kept.len() < total;
    (kept, truncated)
}

#[cfg(test)]
mod tests {
    /// The page cache keys a search by its query's `Debug` text.
    #[test]
    fn different_patterns_print_differently() {
        let one = super::compile_pattern("א.ב").unwrap();
        let other = super::compile_pattern("ג.ד").unwrap();
        assert_ne!(format!("{one:?}"), format!("{other:?}"));
    }

    use super::*;
    use tantivy_fst::Automaton;

    fn accepts<A: Automaton>(a: &A, s: &str) -> bool {
        let mut state = a.start();
        for &b in s.as_bytes() {
            if !a.can_match(&state) {
                return false;
            }
            state = a.accept(&state, b);
        }
        a.is_match(&state)
    }

    #[test]
    fn whole_term_semantics() {
        let dfa = compile_pattern("(?:ו|ב)?שבת").unwrap();
        assert!(accepts(dfa.as_ref(), "שבת"));
        assert!(accepts(dfa.as_ref(), "בשבת"));
        assert!(!accepts(dfa.as_ref(), "בשבתות"));
        assert!(!accepts(dfa.as_ref(), "שב"));
    }

    #[test]
    fn rejects_what_tantivy_fst_rejects() {
        for bad in [
            "^שבת",
            "שבת$",
            r"\bשבת",
            "שב.*?ת",
            "(?-u:\\xFF)",
            "(",
            "[א-",
        ] {
            assert!(
                tantivy_fst::Regex::new(bad).is_err(),
                "tantivy-fst accepted {bad:?}"
            );
            assert!(compile_pattern(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn matched_branch_is_the_lowest_accepting_branch() {
        let branches: Vec<String> = ["שבת", ".{0,2}שבת", "שבת.{0,2}"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let automata = compile_branches(&branches).unwrap();
        let dfa = automata.single().unwrap();
        assert_eq!(dfa.matched_branch("שבת".as_bytes()), Some(0));
        assert_eq!(dfa.matched_branch("בשבת".as_bytes()), Some(1));
        assert_eq!(dfa.matched_branch("שבתו".as_bytes()), Some(2));
        assert_eq!(dfa.matched_branch("בשבתו".as_bytes()), None);
    }

    #[test]
    fn a_quoted_term_ranks_by_the_branch_of_its_quote_free_spelling() {
        let automata = build_uncached(&["רמבם".to_string(), "ה.*".to_string()]).unwrap();
        let dfa = automata.single().unwrap();
        assert_eq!(quote_transparent_branch(dfa, "רמב\"ם".as_bytes()), Some(0));
        assert_eq!(quote_transparent_branch(dfa, "הרמב\"ם".as_bytes()), Some(1));
        assert_eq!(quote_transparent_branch(dfa, "\"".as_bytes()), None);
    }

    #[test]
    fn cache_serves_repeats_and_failures() {
        let pattern = vec!["(?:קאש|טסט)מטמון".to_string()];
        let before = builds_on_this_thread();
        compile_branches(&pattern).unwrap();
        compile_branches(&pattern).unwrap();
        compile_pattern("(?:קאש|טסט)מטמון").unwrap();
        assert_eq!(builds_on_this_thread() - before, 1);

        let bad = vec!["(?:א|ב".to_string()];
        let before = builds_on_this_thread();
        assert!(compile_branches(&bad).is_err());
        assert!(compile_branches(&bad).is_err());
        assert_eq!(builds_on_this_thread() - before, 1);
    }

    fn segments_with_terms(batches: &[&[&str]]) -> Vec<Arc<InvertedIndexReader>> {
        let mut schema = tantivy::schema::Schema::builder();
        let field = schema.add_text_field("term", tantivy::schema::STRING);
        let index = tantivy::Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 50_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for batch in batches {
            for term in *batch {
                writer.add_document(tantivy::doc!(field => *term)).unwrap();
            }
            writer.commit().unwrap();
        }
        let reader = index.reader().unwrap();
        reader
            .searcher()
            .segment_readers()
            .iter()
            .map(|s| s.inverted_index(field).unwrap())
            .collect()
    }

    fn collect_both_modes<T>(
        segments: &[Arc<InvertedIndexReader>],
        automata: &TermAutomata,
        extra: &[T],
        cap: usize,
    ) -> (Vec<RankedTerm>, bool)
    where
        T: tantivy_fst::Automaton + Sync,
        T::State: Clone,
    {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        pool.install(|| {
            let parallel =
                collect_ranked(segments, automata, extra, cap, ScanMode::Parallel).unwrap();
            let inline = collect_ranked(segments, automata, extra, cap, ScanMode::Inline).unwrap();
            assert_eq!(parallel, inline);
            parallel
        })
    }

    #[test]
    fn rayon_owners_parallelize_segments_while_duplicates_stay_on_their_worker() {
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Condvar;
        use std::time::Duration;

        struct WorkerProbe<'a> {
            inner: &'a TermDfa,
            workers: Mutex<HashSet<usize>>,
            changed: Condvar,
            wait_for_peer: AtomicBool,
        }
        impl Automaton for WorkerProbe<'_> {
            type State = StateID;

            fn start(&self) -> StateID {
                let worker = rayon::current_thread_index().expect("scan runs in the private pool");
                let mut workers = self.workers.lock().unwrap();
                workers.insert(worker);
                self.changed.notify_all();
                // A bounded rendezvous proves actual overlap without a timing
                // threshold. A serial regression times out and fails cleanly.
                if self.wait_for_peer.swap(false, Ordering::Relaxed) {
                    drop(
                        self.changed
                            .wait_timeout_while(workers, Duration::from_secs(10), |workers| {
                                workers.len() < 2
                            })
                            .unwrap(),
                    );
                }
                self.inner.start()
            }
            fn is_match(&self, state: &StateID) -> bool {
                self.inner.is_match(state)
            }
            fn can_match(&self, state: &StateID) -> bool {
                self.inner.can_match(state)
            }
            fn accept(&self, state: &StateID, byte: u8) -> StateID {
                self.inner.accept(state, byte)
            }
        }

        let segments = segments_with_terms(&[&["a", "b"], &["a", "c"], &["b"], &["c"]]);
        let automata = TermAutomata { parts: Vec::new() };
        let dfa = compile_pattern(".*").unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let mut reference = None;
        for mode in [ScanMode::Parallel, ScanMode::Inline] {
            let probe = WorkerProbe {
                inner: &dfa,
                workers: Mutex::default(),
                changed: Condvar::new(),
                wait_for_peer: AtomicBool::new(matches!(mode, ScanMode::Parallel)),
            };
            let result = pool
                .install(|| {
                    collect_ranked(&segments, &automata, std::slice::from_ref(&probe), 10, mode)
                })
                .unwrap();
            let workers = probe.workers.lock().unwrap().len();
            match mode {
                ScanMode::Parallel => {
                    assert_eq!(
                        workers, 2,
                        "an uncontended owner must use both scan workers"
                    );
                    assert!(!result.1);
                    reference = Some(result);
                }
                ScanMode::Inline => {
                    assert_eq!(
                        workers, 1,
                        "a duplicate scan must never yield to another worker"
                    );
                    assert_eq!(Some(result), reference);
                }
            }
        }
    }

    #[test]
    fn capped_union_keeps_branch_priority_and_segment_frequencies() {
        let segments = segments_with_terms(&[&["a", "b", "z", "z"], &["c", "d", "z"]]);
        let patterns = ["z".to_owned(), ".*".to_owned()];
        for split in [false, true] {
            let automata = if split {
                // Force a split independently of the platform's DFA size.
                TermAutomata {
                    parts: patterns
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            Arc::new(
                                TermDfa::new(
                                    build_dfa(&[parse(p).unwrap()]).unwrap(),
                                    i,
                                    std::slice::from_ref(p),
                                )
                                .unwrap(),
                            )
                        })
                        .collect(),
                }
            } else {
                build_uncached(&patterns).unwrap()
            };
            let (ranked, capped) = collect_both_modes::<TermDfa>(&segments, &automata, &[], 3);
            assert!(capped);
            assert_eq!(ranked.len(), 3);
            assert_eq!(
                ranked[0],
                RankedTerm {
                    term: "z".into(),
                    branch: 0,
                    doc_freq: 3
                }
            );
            // The broad branch also accepts z, but must not count its frequency twice.
            assert!(ranked[1..].iter().all(|t| t.branch == 1 && t.doc_freq == 1));
        }
    }

    #[test]
    fn capped_union_keeps_quote_transparent_exact_terms() {
        let segments = segments_with_terms(&[&["a", "aa", "aaa", "רמב\"ם"]]);
        let automata = compile_branches(&["רמבם".into(), "a.*".into()]).unwrap();
        let (ranked, capped) = collect_both_modes::<TermDfa>(&segments, &automata, &[], 2);
        assert!(capped);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].term, "רמב\"ם");
        assert_eq!(ranked[0].branch, 0);
    }

    #[test]
    fn capped_extra_automaton_stays_after_regex_branches() {
        let segments = segments_with_terms(&[&["a", "aa", "aaa", "z"]]);
        let automata = compile_branches(&["z".into()]).unwrap();
        let extra = [tantivy_fst::Regex::new("a.*").unwrap()];
        let (ranked, capped) = collect_both_modes(&segments, &automata, &extra, 3);
        assert!(capped);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].term, "z");
        assert_eq!(ranked[0].branch, 0);
        assert!(ranked[1..].iter().all(|t| t.branch == 1));
    }

    #[test]
    fn scoped_scan_keeps_work_cap_and_exact_branch_priority() {
        let segments = segments_with_terms(&[&["aa", "ab", "ac", "z"]]);
        let scope = [SegmentTermScope::Documents(vec![3])];
        let cancellation = crate::lexical_cancellation::LexicalFlag::default();
        for mode in [ScanMode::Parallel, ScanMode::Inline] {
            let broad = compile_branches(&[".*".into()]).unwrap();
            let (terms, capped) = collect_ranked_in_scope::<TermDfa>(
                &segments,
                &broad,
                &[],
                3,
                mode,
                Some(&scope),
                &cancellation,
            )
            .unwrap();
            assert!(terms.is_empty());
            assert!(
                capped,
                "rejected terms still consume the dictionary-work cap"
            );
            let (terms, capped) = collect_ranked_in_scope::<TermDfa>(
                &segments,
                &broad,
                &[],
                5,
                mode,
                Some(&scope),
                &cancellation,
            )
            .unwrap();
            assert_eq!(
                terms.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
                ["z"]
            );
            assert!(!capped);

            let priority = compile_branches(&["z".into(), ".*".into()]).unwrap();
            let (terms, capped) = collect_ranked_in_scope::<TermDfa>(
                &segments,
                &priority,
                &[],
                3,
                mode,
                Some(&scope),
                &cancellation,
            )
            .unwrap();
            assert!(capped);
            assert_eq!(terms.len(), 1);
            assert_eq!(terms[0].term, "z");
            assert_eq!(terms[0].branch, 0);
        }
    }

    #[test]
    fn scoped_scan_checks_cancellation_while_visiting_rejected_terms() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct CancelsOnStart<'a> {
            inner: &'a TermDfa,
            cancel: &'a AtomicBool,
        }
        impl Automaton for CancelsOnStart<'_> {
            type State = StateID;
            fn start(&self) -> StateID {
                self.cancel.store(true, Ordering::Relaxed);
                self.inner.start()
            }
            fn is_match(&self, state: &StateID) -> bool {
                self.inner.is_match(state)
            }
            fn can_match(&self, state: &StateID) -> bool {
                self.inner.can_match(state)
            }
            fn accept(&self, state: &StateID, byte: u8) -> StateID {
                self.inner.accept(state, byte)
            }
        }

        let segments = segments_with_terms(&[&["aa", "ab", "ac", "z"]]);
        let scope = [SegmentTermScope::Documents(vec![3])];
        let automata = TermAutomata { parts: Vec::new() };
        let dfa = compile_pattern(".*").unwrap();
        for mode in [ScanMode::Parallel, ScanMode::Inline] {
            let cancel = Arc::new(AtomicBool::new(false));
            let probe = CancelsOnStart {
                inner: &dfa,
                cancel: &cancel,
            };
            let result = collect_ranked_in_scope(
                &segments,
                &automata,
                &[probe],
                10,
                mode,
                Some(&scope),
                &crate::lexical_cancellation::LexicalFlag::shared(&cancel),
            );
            assert!(
                result.is_err(),
                "cancellation happens inside the dictionary scan"
            );
        }
    }
}
