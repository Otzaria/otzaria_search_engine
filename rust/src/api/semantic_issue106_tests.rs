// Included in `semantic_sessions`: the lexical half's cancellation, candidate reuse within a
// call, the optional `SemanticOnly` count, and the sessions' byte budget (issue #106).

use crate::lexical_cancellation::LexicalFlag;
use crate::semantic_session::{hooks, SESSION_BYTES};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Barrier};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

/// An end covers calls that already started, including ones queued behind a page of the
/// same list. A fresh call after the end may start and retain a new session normally.
#[test]
fn an_ended_session_is_not_restored_by_a_previously_queued_page() {
    let _serial = serialized();
    let (engine, _index, _semantic) = sabbath();
    let id = "queued-before-end";
    let identity = paging_fingerprint(format_args!("id={id:?}"));
    let slot = Arc::new(SemanticPagingSlot::default());
    engine
        .paging_identities
        .lock()
        .unwrap()
        .put(identity, Arc::clone(&slot));
    let lease = slot
        .acquire(&SearchCancellation::default(), &engine.paging_identities)
        .unwrap();
    std::thread::scope(|scope| {
        let engine = &engine;
        let pending =
            scope.spawn(move || served(engine, SemanticRetrievalMode::Hybrid, Some(id), 0));
        let deadline = Instant::now() + WAIT;
        // Local handle, identity cache and lease own three references. The fourth proves
        // the request has entered acquire, where the lease keeps it queued.
        while Arc::strong_count(&slot) < 4 {
            assert!(Instant::now() < deadline, "the request never queued");
            std::thread::yield_now();
        }
        engine.end_semantic_session(id.into());
        drop(lease);
        assert!(!pending.join().unwrap().results.is_empty());
    });
    assert_eq!(engine.semantic_sessions.len(), 0);
    let fresh = served(&engine, SemanticRetrievalMode::Hybrid, Some(id), 5);
    assert!(fresh.session_restarted);
    assert_eq!(engine.semantic_sessions.len(), 1);
    assert!(!served(&engine, SemanticRetrievalMode::Hybrid, Some(id), 5).session_restarted);
}

#[allow(clippy::too_many_arguments)]
fn shabbat(
    engine: &SearchEngine,
    mode: SemanticRetrievalMode,
    lexical_count: bool,
    id: Option<&str>,
    offset: u32,
    limit: u32,
    order: Option<ResultsOrder>,
    token: &SemanticCancellationToken,
) -> Result<SemanticSearchResponse, SemanticError> {
    engine.search_semantic_with_lexical_count(
        "שבת".to_string(),
        Vec::new(),
        limit,
        offset,
        SemanticLexicalMode::Exact,
        0,
        mode,
        None,
        false,
        false,
        None,
        None,
        id.map(str::to_string),
        order,
        token,
        None,
        lexical_count,
    )
}

fn served(
    engine: &SearchEngine,
    mode: SemanticRetrievalMode,
    id: Option<&str>,
    offset: u32,
) -> SemanticSearchResponse {
    shabbat(
        engine,
        mode,
        true,
        id,
        offset,
        5,
        None,
        &SemanticCancellationToken::new(),
    )
    .unwrap()
}

fn hydrated(engine: &SearchEngine) -> u64 {
    engine.semantic_sessions.hydrated.load(Ordering::Relaxed)
}

/// Everything a response says, for responses that must be identical.
fn everything(response: &SemanticSearchResponse) -> String {
    let hits: Vec<_> = response
        .results
        .iter()
        .map(|hit| {
            (
                &hit.file_path,
                hit.id,
                hit.fused_score.to_bits(),
                hit.lexical_score.map(f32::to_bits),
                hit.semantic_score.map(f32::to_bits),
                &hit.snippet_html,
                hit.is_highlighted,
                hit.merged_count,
                hit.merged.len(),
                hit.text_status == TextStatus::Ok,
                hit.matched_window,
            )
        })
        .collect();
    format!(
        "{hits:?} {} {} {:?} {} {} {} {} {:?}",
        response.total_count,
        response.lexical_total_count,
        response.group_count,
        response.truncated,
        response.has_more,
        response.candidate_window_truncated,
        response.lexical_count_skipped,
        response.timings.map(|timings| timings.expansions),
    )
}

/// The token cancelled in the semantic half reaches the lexical half running beside it,
/// which stops before it hydrates anything; without the bridge the hook would time out.
#[test]
fn the_token_stops_the_lexical_half_running_beside_the_semantic_one() {
    let _serial = serialized();
    for mode in [
        SemanticRetrievalMode::Hybrid,
        SemanticRetrievalMode::SemanticOnly,
    ] {
        let (engine, _index, _semantic) = sabbath();
        hooks::on_lexical_phase(|| {
            let flag = LexicalFlag::current();
            let deadline = Instant::now() + WAIT;
            while !flag.is_set() {
                assert!(Instant::now() < deadline, "the token never reached it");
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let token = SemanticCancellationToken::new();
        let (result, _) = cancelling_at(Some(At::Sidecar), || {
            shabbat(&engine, mode, true, None, 0, 5, None, &token)
        });
        assert_eq!(result.err(), Some(SemanticError::cancelled()), "{mode:?}");
        assert_eq!(hydrated(&engine), 0, "{mode:?}");
        assert_eq!(engine.semantic_sessions.len(), 0, "{mode:?}");
    }
}

/// A lexical half the token stopped after the semantic half had finished is a cancelled
/// search, not an internal failure, and the next search is served as one never cancelled.
#[test]
fn a_lexical_half_the_token_stopped_is_cancelled_not_internal() {
    let _serial = serialized();
    for mode in [
        SemanticRetrievalMode::Hybrid,
        SemanticRetrievalMode::SemanticOnly,
    ] {
        let (engine, _index, _semantic) = sabbath();
        let expected = everything(&served(&engine, mode, Some("expected"), 0));
        let before = hydrated(&engine);
        let token = SemanticCancellationToken::new();
        let (done, semantic_done) = mpsc::channel();
        hooks::on_semantic_half(move || done.send(()).unwrap());
        let flag = token.flag.clone();
        hooks::on_lexical_phase(move || {
            semantic_done.recv_timeout(WAIT).unwrap();
            flag.cancel();
        });
        let result = shabbat(&engine, mode, true, Some("cancelled"), 0, 5, None, &token);
        assert_eq!(result.err(), Some(SemanticError::cancelled()), "{mode:?}");
        assert_eq!(
            hydrated(&engine),
            before,
            "{mode:?}: it stopped before hydrating"
        );
        assert_eq!(
            everything(&served(&engine, mode, Some("after"), 0)),
            expected,
            "{mode:?}"
        );
    }
}

/// The lexical fallback's count and page stop with the token, before the page is ready;
/// the count's opt-out holds there too.
#[test]
fn the_lexical_fallback_stops_with_the_token() {
    let _serial = serialized();
    let (mut engine, _index) = make_engine();
    for id in 0..30 {
        add(
            &mut engine,
            id,
            &"שבת ".repeat(id as usize + 1),
            "/books/a.txt",
        );
    }
    engine.commit().unwrap();
    for mode in [
        SemanticRetrievalMode::SemanticOnly,
        SemanticRetrievalMode::Hybrid,
    ] {
        let token = SemanticCancellationToken::new();
        let flag = token.flag.clone();
        hooks::on_lexical_phase(move || flag.cancel());
        let (result, reached) = cancelling_at(None, || {
            shabbat(&engine, mode, true, None, 0, 5, None, &token)
        });
        assert_eq!(result.err(), Some(SemanticError::cancelled()), "{mode:?}");
        assert_eq!(reached, [At::Start], "{mode:?}");

        let (result, reached) = cancelling_at(None, || {
            shabbat(
                &engine,
                mode,
                true,
                None,
                0,
                5,
                None,
                &SemanticCancellationToken::new(),
            )
        });
        let result = result.unwrap();
        assert_eq!(reached, [At::Start, At::Fallback], "{mode:?}");
        assert_eq!(result.fallback_kind, Some(SemanticErrorKind::NotConfigured));
        assert_eq!(result.lexical_total_count, 30, "{mode:?}");
        assert!(!result.lexical_count_skipped);
    }
    let skipped = shabbat(
        &engine,
        SemanticRetrievalMode::SemanticOnly,
        false,
        None,
        0,
        5,
        None,
        &SemanticCancellationToken::new(),
    )
    .unwrap();
    assert!(skipped.lexical_count_skipped);
    assert_eq!((skipped.lexical_total_count, skipped.truncated), (0, false));
}

/// Two searches side by side: cancelling one, in its lexical half, leaves the other's page
/// what it would have been, and the shared caches what they were.
#[test]
fn cancelling_one_search_leaves_another_running_beside_it_whole() {
    let _serial = serialized();
    let (engine, _index, _semantic) = sabbath();
    let hybrid = SemanticRetrievalMode::Hybrid;
    let expected = everything(&served(&engine, hybrid, Some("expected"), 0));
    let both = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let cancelled = scope.spawn(|| {
            let token = SemanticCancellationToken::new();
            let flag = token.flag.clone();
            let both = Arc::clone(&both);
            hooks::on_lexical_phase(move || {
                both.wait();
                flag.cancel();
            });
            shabbat(&engine, hybrid, true, Some("a"), 0, 5, None, &token)
        });
        let other = scope.spawn(|| {
            let both = Arc::clone(&both);
            hooks::on_lexical_phase(move || {
                both.wait();
            });
            served(&engine, hybrid, Some("b"), 0)
        });
        assert_eq!(
            cancelled.join().unwrap().err(),
            Some(SemanticError::cancelled())
        );
        assert_eq!(everything(&other.join().unwrap()), expected);
    });
    assert_eq!(everything(&served(&engine, hybrid, Some("c"), 0)), expected);
}

/// An ordered session widens its window until the candidates run out: each lexical
/// candidate is hydrated once in the call, and the session is what hydrating every window
/// afresh gave.
#[test]
fn widening_the_window_hydrates_each_candidate_once() {
    let _serial = serialized();
    let (engine, _index, _semantic) = sabbath();
    let collect = |fresh: bool| {
        engine.semantic_sessions.invalidate();
        let hydrated_before = hydrated(&engine);
        let expansions_before = expansions(&engine);
        hooks::set_fresh_candidates(fresh);
        let response = shabbat(
            &engine,
            SemanticRetrievalMode::Hybrid,
            true,
            None,
            0,
            1,
            Some(ResultsOrder::Generation),
            &SemanticCancellationToken::new(),
        );
        hooks::set_fresh_candidates(false);
        let pages: Vec<String> = (0..9)
            .map(|offset| everything(&served_ordered(&engine, offset * 5)))
            .collect();
        (
            everything(&response.unwrap()),
            pages,
            hydrated(&engine) - hydrated_before,
            expansions(&engine) - expansions_before,
        )
    };
    let (fresh, fresh_pages, fresh_hydrated, fresh_expansions) = collect(true);
    let (reused, reused_pages, reused_hydrated, reused_expansions) = collect(false);
    assert!(reused_expansions >= 3, "{reused_expansions}");
    assert_eq!(reused_expansions, fresh_expansions);
    assert_eq!(reused, fresh);
    assert_eq!(reused_pages, fresh_pages);
    assert_eq!(reused_hydrated, 40, "every line of the two books, once");
    assert!(fresh_hydrated > reused_hydrated, "{fresh_hydrated}");
}

fn served_ordered(engine: &SearchEngine, offset: u32) -> SemanticSearchResponse {
    shabbat(
        engine,
        SemanticRetrievalMode::Hybrid,
        true,
        None,
        offset,
        1,
        Some(ResultsOrder::Generation),
        &SemanticCancellationToken::new(),
    )
    .unwrap()
}

/// `SemanticOnly` asked not to count runs no lexical phase and says the count is skipped;
/// its results are the counted search's, a later page that asks for the count gets it
/// once, and other modes count regardless.
#[test]
fn semantic_only_can_skip_the_lexical_count() {
    let _serial = serialized();
    let (engine, _index, _semantic) = sabbath();
    let only = SemanticRetrievalMode::SemanticOnly;
    let token = SemanticCancellationToken::new();
    let counted = shabbat(&engine, only, true, Some("counted"), 0, 5, None, &token).unwrap();
    assert!(!counted.lexical_count_skipped);
    assert_eq!(counted.lexical_total_count, 40);

    let ran = Arc::new(AtomicBool::new(false));
    let probe = Arc::clone(&ran);
    hooks::on_lexical_phase(move || probe.store(true, Ordering::SeqCst));
    let skipped = shabbat(&engine, only, false, Some("skipped"), 0, 5, None, &token).unwrap();
    assert!(
        hooks::take_lexical_phase().is_some() && !ran.load(Ordering::SeqCst),
        "a lexical phase ran"
    );
    assert!(skipped.lexical_count_skipped);
    assert_eq!((skipped.lexical_total_count, skipped.truncated), (0, false));
    assert_eq!(bits(&skipped), bits(&counted));
    let skipped_again = shabbat(&engine, only, false, Some("skipped"), 5, 5, None, &token).unwrap();
    assert!(skipped_again.lexical_count_skipped);

    shabbat(&engine, only, true, Some("counted"), 5, 5, None, &token).unwrap();
    let next = shabbat(&engine, only, true, Some("skipped"), 10, 5, None, &token).unwrap();
    assert!(!next.session_restarted);
    assert!(!next.lexical_count_skipped);
    assert_eq!(next.lexical_total_count, counted.lexical_total_count);
    assert_eq!(
        bits(&next),
        bits(&shabbat(&engine, only, true, Some("counted"), 10, 5, None, &token).unwrap())
    );

    let hybrid = shabbat(
        &engine,
        SemanticRetrievalMode::Hybrid,
        false,
        None,
        0,
        5,
        None,
        &token,
    )
    .unwrap();
    assert!(!hybrid.lexical_count_skipped);
    assert_eq!(hybrid.lexical_total_count, 40);
}

/// A kept session is counted against the budget; an ended list lets its session go and
/// restarts explicitly, and a page of it that was running when it ended is not kept.
#[test]
fn an_ended_session_goes_and_its_running_page_is_not_kept() {
    let _serial = serialized();
    let (engine, _index, _semantic) = sabbath();
    let hybrid = SemanticRetrievalMode::Hybrid;
    let first = served(&engine, hybrid, Some("list"), 0);
    let bytes = engine.semantic_sessions.total_bytes();
    assert!(bytes > 0 && bytes <= SESSION_BYTES, "{bytes}");
    engine.end_semantic_session("list".to_string());
    engine.end_semantic_session("never-searched".to_string());
    assert_eq!(engine.semantic_sessions.len(), 0);
    let next = served(&engine, hybrid, Some("list"), 5);
    assert!(next.session_restarted);
    assert_eq!(bits(&next), bits(&first));

    let engine = &engine;
    let (reached, running) = mpsc::channel();
    let (ended, end_done) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            running.recv_timeout(WAIT).unwrap();
            engine.end_semantic_session("racing".to_string());
            ended.send(()).unwrap();
        });
        hooks::on_lexical_phase(move || {
            reached.send(()).unwrap();
            end_done.recv_timeout(WAIT).unwrap();
        });
        let page = served(engine, hybrid, Some("racing"), 0);
        assert_eq!(bits(&page), bits(&first));
    });
    assert!(served(engine, hybrid, Some("racing"), 5).session_restarted);
    assert!(!served(engine, hybrid, Some("racing"), 5).session_restarted);
}

/// What a deep session holds, and what reusing candidates saves it: `cargo test --features
/// semantic-mock deep_session -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement"]
fn deep_session_bytes_and_hydration() {
    let _serial = serialized();
    let lines: Vec<String> = (0..3000)
        .map(|n| format!("שבת {n} ויאמר אלהים יהי אור ויהי אור וירא אלהים את האור כי טוב"))
        .collect();
    let (engine, _index, _semantic) = engine_over(&[(BASE, "/base", lines)], &[BASE]);
    for fresh in [true, false, true, false, true, false, true, false] {
        engine.semantic_sessions.invalidate();
        let hydrated_before = hydrated(&engine);
        hooks::set_fresh_candidates(fresh);
        let started = Instant::now();
        let response = shabbat(
            &engine,
            SemanticRetrievalMode::Hybrid,
            true,
            None,
            0,
            1,
            Some(ResultsOrder::Generation),
            &SemanticCancellationToken::new(),
        )
        .unwrap();
        hooks::set_fresh_candidates(false);
        let timings = response.timings.unwrap();
        let bytes = engine.semantic_sessions.total_bytes();
        println!(
            "fresh={fresh} wall_ms={} expansions={} lexical_ms={:.1} semantic_ms={:.1} \
             fuse_ms={:.1} hydrate_ms={:.1} hydrated={} candidates={} session_bytes={bytes} \
             per_result={}",
            started.elapsed().as_millis(),
            timings.expansions,
            timings.lexical_ms,
            timings.semantic_ms,
            timings.fuse_ms,
            timings.hydrate_ms,
            hydrated(&engine) - hydrated_before,
            response.total_count,
            bytes / response.total_count.max(1) as usize,
        );
    }
}

/// A traced semantic search records the timings it measures; a cancelled one, its drain.
#[test]
fn a_traced_semantic_search_records_its_own_timings() {
    let _serial = serialized();
    let (engine, _index, _semantic) = sabbath();
    crate::request_trace::testing::with_tracing(true, || {
        // The lexical half runs on its own thread: trace what it begins too.
        let opted = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&opted);
        hooks::on_lexical_phase(move || {
            crate::request_trace::testing::opt_in_this_thread();
            probe.store(true, Ordering::SeqCst);
        });
        let response = served(&engine, SemanticRetrievalMode::Hybrid, None, 0);
        assert!(opted.load(Ordering::SeqCst));
        let timings = response.timings.unwrap();
        let token = SemanticCancellationToken::new();
        token.cancel();
        let cancelled = shabbat(
            &engine,
            SemanticRetrievalMode::Hybrid,
            true,
            None,
            0,
            5,
            None,
            &token,
        );
        assert_eq!(cancelled.err(), Some(SemanticError::cancelled()));
        // One record a search: its lexical half begins no lexical request.
        let traces = crate::request_trace::testing::traces();
        assert_eq!(traces.len(), 2, "{traces:?}");
        let (page, stopped) = (&traces[0], &traces[1]);
        assert_eq!(page["outcome"], "completed");
        assert_eq!(
            page["stages"]["fuse"]["us"],
            (timings.fuse_ms * 1000.0).round() as u64
        );
        for stage in ["semantic_lexical", "semantic", "semantic_hydrate", "page"] {
            assert_eq!(page["stages"][stage]["calls"], 1, "{stage}: {page}");
        }
        assert_eq!(stopped["outcome"], "cancelled");
        assert!(stopped["cancel_to_end_us"].is_u64());
    });
}
