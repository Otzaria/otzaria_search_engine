//! Engine diagnostics for measuring the app: request traces and highlight pattern counters.
//! JSON, as `native_build_info`, so that new keys never change the generated bindings.

use flutter_rust_bridge_macros::frb;

use crate::api::search_engine::SearchEngine;

/// Turns the request trace on or off (off by default). While on, each lexical call and
/// semantic search records its stage timings, cache hits and misses, and how long it ran
/// after a cancel. A lexical record carries its `cancel_request_id`; a semantic record has
/// a null `request_id` and the same `api` for every search. `/…/` regex streams are not traced.
#[frb(sync)]
pub fn set_engine_tracing(enabled: bool) {
    crate::request_trace::set_enabled(enabled);
}

#[frb(sync)]
pub fn engine_tracing_enabled() -> bool {
    crate::request_trace::enabled()
}

/// The finished request traces, oldest first, and how many the bounded buffer dropped;
/// taking them empties it.
pub fn take_engine_traces() -> String {
    crate::request_trace::take().to_string()
}

/// Display highlight pattern computations since `engine` opened: started, completed,
/// cancelled, failed and served from its cache, and the cache's size.
pub fn engine_highlight_pattern_stats(engine: &SearchEngine) -> String {
    engine.highlight_pattern_stats().to_string()
}
