use super::*;
use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Duration;
use tempfile::TempDir;

type AfterGate = Box<dyn FnOnce(&TermCacheKey)>;

thread_local! {
    static AFTER_GATE: RefCell<Option<AfterGate>> = const { RefCell::new(None) };
}

// Only this test's primer thread installs a hook. Taking it before calling it
// keeps the hook one-shot even if the callback reenters.
pub(super) fn after_materialize_gate(key: &TermCacheKey) {
    let hook = AFTER_GATE.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook(key);
    }
}

const LINES: [&str; 4] = [
    "בראשית ברא אלהים את השמים",
    "ויאמר אלהים יהי אור ברא",
    "אלהים ברא",
    "ברא דבר אחר",
];

fn fixture() -> (SearchEngine, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
    // Both calls must contend for the same snapshot, even on a slow runner:
    // a delayed watcher reload would otherwise give the search a different key.
    engine.index_reader = engine
        .index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    for (ordinal, text) in LINES.iter().enumerate() {
        engine
            .add_document(
                ordinal as u32,
                "ספר",
                "שורה",
                "/order/book",
                text,
                ordinal as u64,
                false,
                "id:1",
                None,
                None,
            )
            .unwrap();
        // Keep several real segment scans under each term materialization.
        engine.commit().unwrap();
    }
    assert_eq!(engine.index_reader.searcher().segment_readers().len(), 4);
    (engine, dir)
}

fn any_order_search(engine: &SearchEngine) -> Result<Vec<SearchResult>> {
    engine.search_advanced(
        "אלהים ברא".into(),
        String::new(),
        vec![],
        10,
        0,
        0,
        0,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        ResultsOrder::Catalogue,
        false,
        false,
        SearchScope::WordDistance,
        SearchScope::WordDistance,
        None,
        None,
        None,
        Some(true),
        None,
        None,
        None,
    )
}

#[test]
fn cold_any_order_search_on_rayon_finishes_while_highlight_primer_owns_term_work() {
    for threads in [1, 2, 4] {
        search_while_primer_owns_term_work(threads);
    }
}

fn search_while_primer_owns_term_work(threads: usize) {
    const DEADLINE: Duration = Duration::from_secs(10);
    let (engine, _dir) = fixture();
    let generation = engine.index_reader.searcher().generation().generation_id();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap();

    let (ready, initially_cold, search_before_release, primer, search_thread) =
        std::thread::scope(|scope| {
            // The release sender belongs to this scope so an unexpected panic also
            // disconnects the receiver before scoped threads are joined.
            let (release_tx, release_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (finished_tx, finished_rx) = mpsc::channel();
            let engine = &engine;
            let primer = scope.spawn(move || {
                assert!(rayon::current_thread_index().is_none());
                AFTER_GATE.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |key| {
                        assert!(ready_tx.send(key.clone()).is_ok());
                        // A disconnected sender also releases the owner on failure.
                        let _ = release_rx.recv();
                    }));
                });
                engine.generate_index_highlight_pattern(
                    "אלהים ברא".into(),
                    0,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    Some(true),
                    None,
                    None,
                )
            });
            let ready = ready_rx.recv_timeout(DEADLINE);
            let owned_key = ready.as_ref().ok().cloned();
            let initially_cold = owned_key
                .as_ref()
                .is_some_and(|key| engine.term_cache.lock().unwrap().peek(key).is_none());
            let pool = &pool;
            let search = scope.spawn(move || {
                let results = pool.install(|| {
                    assert!(rayon::current_thread_index().is_some());
                    any_order_search(engine)
                });
                // The primer is still paused before computing this key. Its new
                // cache entry can therefore only have come from the real search.
                let computed_owned_key = owned_key
                    .as_ref()
                    .is_some_and(|key| engine.term_cache.lock().unwrap().peek(key).is_some());
                let _ = finished_tx.send((results, computed_owned_key));
            });
            let search_before_release = ready
                .as_ref()
                .ok()
                .map(|_| finished_rx.recv_timeout(DEADLINE));

            // Never panic on the timeout until the real primer is released and both
            // APIs have returned. The old blocking gate therefore fails cleanly.
            let _ = release_tx.send(());
            (
                ready,
                initially_cold,
                search_before_release,
                primer.join(),
                search.join(),
            )
        });

    assert!(search_thread.is_ok(), "the Rayon search thread panicked");
    let owned_key = ready.expect("the real primer must acquire a cold term gate");
    assert_eq!(owned_key.generation, generation);
    assert!(
        initially_cold,
        "the owned key must be absent before the search"
    );
    let (results, computed_owned_key) = search_before_release
        .expect("the primer acquired its gate")
        .expect("a Rayon search must finish while the primer still owns its term gate");
    let results = results.unwrap();
    assert!(
        computed_owned_key,
        "the search must compute the exact generation/field/term/budgets owned by the primer"
    );
    assert_eq!(
        results
            .iter()
            .map(|result| result.segment)
            .collect::<Vec<_>>(),
        [0, 2]
    );
    let pattern = primer.unwrap().unwrap().expect("the primer must finish");
    let matcher = pattern.matcher.expect("the indexed pattern has a matcher");
    for (segment, line) in LINES.iter().enumerate() {
        assert_eq!(
            !matcher.find_matches((*line).into(), Vec::new()).is_empty(),
            [0, 2].contains(&segment),
            "search and the completed primer must agree for line {segment}"
        );
    }
}

fn add_line(engine: &mut SearchEngine, ordinal: u32, text: &str) {
    engine
        .add_document(
            ordinal,
            "ספר",
            "שורה",
            "/order/book",
            text,
            ordinal as u64,
            false,
            "id:1",
            None,
            None,
        )
        .unwrap();
}

/// The engine as FRB holds it: `&self` calls share the lock, `&mut self` calls own it.
/// A search issued while a commit holds the writer is not held up by it: it returns the
/// snapshot from before the commit, and the first search after the commit sees the change.
#[test]
fn a_search_is_not_held_up_by_a_commit() {
    let (mut engine, _dir) = fixture();
    let before = any_order_search(&engine).unwrap().len();
    add_line(&mut engine, 4, "אלהים ברא שוב");
    let (reached, release) = engine.commit_pause.arm();
    let engine = std::sync::RwLock::new(engine);
    std::thread::scope(|scope| {
        let committing = scope.spawn(|| engine.read().unwrap().commit());
        reached.wait();
        let (sender, receiver) = mpsc::channel();
        let shared = &engine;
        scope.spawn(move || {
            let hits = any_order_search(&shared.read().unwrap()).unwrap().len();
            sender.send(hits).unwrap();
        });
        let during = receiver.recv_timeout(Duration::from_secs(30));
        release.wait();
        committing.join().unwrap().unwrap();
        assert_eq!(
            during,
            Ok(before),
            "a search during a commit returns at once, on the snapshot before it"
        );
    });
    let engine = engine.into_inner().unwrap();
    assert_eq!(any_order_search(&engine).unwrap().len(), before + 1);
}

/// A search that started on the snapshot before a commit and stores its results after
/// the commit's reload stores nothing: no cache keeps results of a snapshot no searcher
/// reads any more.
#[test]
fn a_search_ending_after_a_commit_caches_nothing_of_the_old_snapshot() {
    let (mut engine, _dir) = fixture();
    let old = page_cache::snapshot_of(&engine.index_reader.searcher());
    let page_key = |snapshot| page_cache::PageKey::new(snapshot, 0, &AllQuery).unwrap();
    add_line(&mut engine, 4, "אלהים ברא שוב");
    engine.commit().unwrap();
    let new = page_cache::snapshot_of(&engine.index_reader.searcher());
    assert_ne!(old, new);

    engine.page_cache.store_total(page_key(old), 3);
    engine
        .page_cache
        .store_ranked(page_key(old), 0, vec![DocAddress::new(0, 0)], 10);
    engine
        .page_cache
        .store_book_counts(page_key(old), Arc::new(HashMap::new()));
    let groups = Arc::new(GroupedPage {
        reps: Vec::new(),
        group_count: 0,
        raw_total: 0,
        truncated: false,
    });
    let group_epoch = engine.grouped_cache.1.load(Ordering::Acquire);
    engine.grouped_cache.put(
        (page_key(old), 0, 0, group_epoch),
        Arc::clone(&groups),
        None,
    );
    assert_eq!(
        engine.page_cache.len(),
        0,
        "old-snapshot page results stayed cached"
    );
    assert_eq!(
        engine.grouped_cache.0.lock().unwrap().len(),
        0,
        "old-snapshot groups stayed cached"
    );

    // The current snapshot is cached as before.
    engine.page_cache.store_total(page_key(new), 4);
    engine
        .grouped_cache
        .put((page_key(new), 0, 0, group_epoch), groups, None);
    assert_eq!(engine.page_cache.len(), 1);
    assert_eq!(engine.grouped_cache.0.lock().unwrap().len(), 1);
}

/// Commits, writes and searches from several threads at once, as FRB runs them: no
/// deadlock, no lost document, and every search reads a whole snapshot.
#[test]
fn commits_writes_and_searches_at_once_lose_nothing() {
    let (engine, _dir) = fixture();
    let before = any_order_search(&engine).unwrap().len();
    let engine = std::sync::RwLock::new(engine);
    let written = 40u32;
    let (done, finished) = mpsc::channel();
    std::thread::scope(|scope| {
        let engine = &engine;
        let done_writer = done.clone();
        scope.spawn(move || {
            for i in 0..written {
                add_line(&mut engine.write().unwrap(), 4 + i, "אלהים ברא עוד");
                std::thread::yield_now();
            }
            done_writer.send("writer").unwrap();
        });
        for name in ["commit a", "commit b"] {
            let done = done.clone();
            scope.spawn(move || {
                for _ in 0..20 {
                    engine.read().unwrap().commit().unwrap();
                }
                done.send(name).unwrap();
            });
        }
        let done_search = done.clone();
        scope.spawn(move || {
            for _ in 0..60 {
                let hits = any_order_search(&engine.read().unwrap()).unwrap().len();
                // At most 10 (the search's limit), never fewer than before the writes.
                assert!((before..=10).contains(&hits), "{hits} hits");
            }
            done_search.send("search").unwrap();
        });
        for _ in 0..4 {
            finished
                .recv_timeout(Duration::from_secs(120))
                .expect("a thread is stuck: deadlock");
        }
    });
    let engine = engine.into_inner().unwrap();
    engine.commit().unwrap();
    assert_eq!(engine.get_document_count(), 4 + u64::from(written));
}
