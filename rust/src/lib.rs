#[cfg(test)]
mod allocation_counter;
pub mod api;
// Source emphasis, with the original token positions retained for scoped searches.
mod bold_text;
// מספרי הספרים וסדר הקטלוג/הדורות — מחוץ ל-crate::api כדי ש-FRB לא ינסה לגזור לו bindings.
mod book_order;
#[cfg(test)]
mod book_order_bench;
#[cfg(test)]
mod book_order_tests;
// ביטוי שנמשך משורה לשורה הבאה — מחוץ ל-crate::api כדי ש-FRB לא ינסה לגזור לו bindings.
mod cross_line;
#[cfg(test)]
mod cross_line_tests;
mod derived_columns;
mod display_highlight;
mod doc_store;
mod first_hit;
#[cfg(feature = "flutter-bridge")]
mod frb_generated;
mod highlight_cache;
mod highlight_matcher;
// Byte-budgeted, cancellable hydration of result pages.
mod hydration;
mod id_lookup;
mod pdf_layout;
#[cfg(test)]
mod pdf_page_tests;
// Display metadata only: note boundaries never enter a token, hash or semantic chunk.
mod note_positions;
mod note_spans;
mod quote_expansion;
#[cfg(test)]
mod quote_parity_tests;
// אכיפת מרווח פר-זוג לשאילתות ביטוי — מחוץ ל-crate::api כדי ש-FRB לא ינסה
// לגזור לו bindings.
mod gap_phrase;
mod hebrew_query;
mod smart_query;
// DFAs over the term dictionary, cached process-wide — outside `api` so FRB ignores it.
mod term_automaton;
#[cfg(test)]
mod term_automaton_equivalence_tests;
// סינון "תחת אותה כותרת" (חיתוך sectionId) — מחוץ ל-crate::api כדי ש-FRB
// לא ינסה לגזור לו bindings.
#[cfg(test)]
mod line_range_tests;
mod line_ranges;
mod section_scope;
// מודול tantivy פנימי — מחוץ ל-crate::api כדי ש-FRB לא ינסה לגזור לו bindings.
mod hebrew_tokenizer;
// The index's tantivy directory, with Windows' transient refusals to replace a file retried.
mod index_directory;
#[cfg(test)]
mod indexing_parity_tests;
// Lives at the crate root (not under `api`) so flutter_rust_bridge — which
// scans `crate::api` — never generates bindings for the dictionary internals.
// Only `SearchEngine::set_magic_dictionary_path`/`has_magic_dictionary` are
// exposed to Dart; everything here is used purely from Rust.
mod magic;
mod negative_query;
mod page_cache;
// The identity of a benchmark run; `rust/tests` include it too, through `#[path]`.
#[cfg(test)]
mod perf_manifest;
// Bounds on page sizes and query budgets one request may ask for.
mod request_limits;
// Opt-in per-request stage timings; `api::diagnostics` turns it on and drains it.
mod request_trace;
// מילוני ההרחבה של החיפוש המתקדם (תרגום ארמי↔עברי, פענוח ראשי-תיבות) —
// מחוץ ל-crate::api כדי ש-FRB לא ינסה לגזור להם bindings.
mod lexical_cancellation;
mod lexicons;
// Line text of official and personal books read from their databases at search time, and the
// choice of SQLite (bundled or the host's) — internal; only thin wrappers live in
// `crate::api`.
#[cfg(test)]
mod external_text_tests;
pub mod inline_notes;
mod line_source;
// The batch behind `SearchEngine::add_library_books`; its types are in `crate::api`.
mod indexing_buffers;
pub mod indexing_diagnostics;
mod library_indexing;
#[cfg(test)]
mod library_indexing_tests;
mod memory_budget;
mod sqlite_host;
// רג'קס מהמשתמש (`/…/`): ניתוח, קמפול מוגבל-גודל וחיפוש שורות — מחוץ ל-crate::api כדי ש-FRB
// לא ינסה לגזור לו bindings.
#[cfg(test)]
mod user_books_text_tests;
mod user_regex;
// Snippets painted onto the line's nikud — outside `api` so FRB ignores it.
mod vocalized_snippet;
// Books of attached databases (`db:<slug>:<bookId>`) read from those databases.
#[cfg(test)]
mod attached_text_tests;
// Real-data benchmark of smart search, opened read-only; outside `api` so FRB ignores it.
#[cfg(test)]
mod smart_search_bench;
// The lexical index seen as the semantic builder's corpus (S4b). At the crate root, not
// under `api`: it is a Rust-to-Rust port between this engine and the semantic sidecar, and
// flutter_rust_bridge must not generate bindings for it — Dart never supplies a corpus.
#[cfg(feature = "semantic-integration")]
pub mod semantic_corpus;
// The plan of a vector build, from the release index, as the sidecar's plan files. At the
// crate root for the reason `semantic_corpus` is.
#[cfg(feature = "semantic-integration")]
pub mod semantic_plan;
// Which `SemanticErrorKind` each sidecar failure is. At the crate root for the reason
// `semantic_corpus` is: it matches the sidecar's error types, which Dart never sees, and
// flutter_rust_bridge must not generate bindings for it. The kinds themselves are in
// `crate::api`, where Dart gets them.
#[cfg(feature = "semantic-integration")]
mod semantic_errors;
// The live index as a vector set's resolver: which books a filter admits, and which live
// lines hold the keys a scan returned. At the crate root for the reason `semantic_errors` is:
// it implements the sidecar's port, which Dart never sees.
#[cfg(feature = "semantic-integration")]
mod semantic_resolver;
// What a filtered search scans beyond the books it admits: the texts a live book holds that
// the vector set records elsewhere. At the crate root for the reason `semantic_resolver` is.
#[cfg(feature = "semantic-integration")]
mod semantic_moves;
// The pages a semantic search has shown, which its next pages continue. At the crate root for
// the reason `semantic_resolver` is.
#[cfg(feature = "semantic-integration")]
mod semantic_session;
// Which clause of a semantic hit answers the query. At the crate root for the same reason.
#[cfg(feature = "semantic-integration")]
mod semantic_highlight;
// What a semantic search's cancellation token holds, and where a search looks at it. At the
// crate root for the same reason: Dart gets the token, in `crate::api`, and nothing here. In
// every build, since the token is part of the API whether or not the sidecar is.
mod search_cancellation;
// The chunk key the index stores for each line, and the recipe it is computed under. At the
// crate root so flutter_rust_bridge generates no bindings for it, and in every build: the
// release index is built by one build and opened by all of them. Public for the Rust side
// alone: the tests and tools hold the recipe to the one a model publishes.
pub mod semantic_keys;
#[cfg(test)]
mod semantic_prep_golden_tests;
pub mod semantic_source;

// Offline rebuild from a verified released index and its authoritative library DB.
#[cfg(all(feature = "semantic-integration", feature = "sqlite-bundled"))]
pub mod semantic_index_builder;
