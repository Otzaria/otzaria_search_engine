//! The application's semantic path, end to end through the public API: a lexical index, a
//! base package built from it by the build binary and installed into a vector set, and that
//! set opened with `SearchEngine::open_semantic_artifact`.
//!
//! Everything here is what a device does: it reads installed line vectors and may embed
//! plugin-supplied query/passage texts, without rebuilding stored library vectors.
//! The build binary stands in for the build machine, and the identity the device supplies
//! is the model's identity file the build used.
//!
//! Gated like `tests/build_semantic_artifact.rs`, and for its reasons: the model is the stub
//! ONNX package, which only the deterministic stand-in serves, and `semantic-onnx` would take
//! it ahead of the stand-in and fail to load it. The stand-in embeds a text as a hash of it,
//! so a query that is a line's exact embedded text scores that line 1.0 and nothing else as
//! high, which is what lets these tests know which line must come back.

#![cfg(all(feature = "semantic-mock", not(feature = "semantic-onnx")))]

use otzaria_semantic_search::semantic::embedding::mock;
use otzaria_semantic_search::semantic::model_package::validate_onnx_package;
use otzaria_semantic_search::semantic::versioning::{ModelIdentity, ModelPackage};
use search_engine::api::search_engine::{
    BookOrderEntry, SearchEngine, SemanticArtifactInput, SemanticBookInput, SemanticBookLineInput,
    SemanticCancellationToken, SemanticCompactionPolicy, SemanticConfigInput, SemanticCoveredBooks,
    SemanticError, SemanticErrorKind, SemanticExecutedMode, SemanticGroupingMode,
    SemanticLexicalMode, SemanticResultSource, SemanticRetrievalMode, SemanticSearchResponse,
    SemanticState, SemanticVectorsInstallInput, SemanticVectorsPackageKind, TextStorage,
};
use search_engine::semantic_keys::production_chunking;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const GENESIS: &str = "/books/genesis.txt";
const BERACHOT: &str = "/books/berachot.txt";
/// The library edition the build labels the index with.
const LIBRARY_VERSION: u32 = 30;
const RELEASE_TAG: &str = "v30-20261001000000";

/// The third line is under `min_embeddable_chars`, so the recipe skips it: four vectors for
/// five lines.
const GENESIS_TEXT: &str = "בראשית ברא אלהים את השמים ואת הארץ\n\
                            והארץ היתה תהו ובהו וחשך על פני תהום רבה\n\
                            או\n\
                            ויאמר אלהים יהי אור ויהי אור";
const BERACHOT_TEXT: &str = "מאימתי קורין את שמע בערבית משעה שהכהנים נכנסין לאכול בתרומתן";
const EMBEDDED: u32 = 4;

/// A line whose exact text a query repeats, so the stand-in must rank it first.
const PROBE_LINE: &str = "ויאמר אלהים יהי אור ויהי אור";

/// One book as `add_text_book` takes it: title, topics, key, catalogue order, text.
type Book = (&'static str, &'static str, &'static str, u32, String);

/// The two books every library here starts from.
fn default_books() -> Vec<Book> {
    vec![
        ("בראשית", "/מקרא/תורה", GENESIS, 0, GENESIS_TEXT.to_string()),
        (
            "משנה ברכות",
            "/משנה/זרעים",
            BERACHOT,
            1,
            BERACHOT_TEXT.to_string(),
        ),
    ]
}

/// What the build machine produced, and where.
struct Library {
    _root: TempDir,
    index: PathBuf,
    /// Where the build put its inputs: the model's identity and the chunking.
    work: PathBuf,
    /// The base package of [`LIBRARY_VERSION`], as published.
    package: PathBuf,
    vectors: PathBuf,
    model_file: PathBuf,
    model: ModelIdentity,
}

impl Library {
    /// The model identity the build used, as the application would ship it.
    fn model_json(&self) -> String {
        serde_json::to_string_pretty(&self.model).unwrap()
    }

    fn input(&self) -> SemanticArtifactInput {
        self.input_with_identity(self.model_json())
    }

    fn input_with_identity(&self, model_identity_json: String) -> SemanticArtifactInput {
        SemanticArtifactInput {
            vectors_dir: self.vectors.to_string_lossy().into_owned(),
            model_path: self.model_file.to_string_lossy().into_owned(),
            model_identity_json,
            onnx_runtime_path: None,
            scan_threads: None,
        }
    }

    /// The index as the application opens it.
    fn engine(&self) -> SearchEngine {
        SearchEngine::new(self.index.to_str().unwrap())
    }
}

fn add_books(engine: &mut SearchEngine, books: &[Book]) {
    let mut places = Vec::new();
    for (title, topics, key, order, text) in books {
        places.push(BookOrderEntry {
            file_path: key.to_string(),
            catalogue_order: *order,
            generation_order: 0,
        });
        engine
            .add_text_book(
                title.to_string(),
                topics.to_string(),
                key.to_string(),
                text.clone(),
                None,
                TextStorage::InIndex,
                None,
                None,
            )
            .unwrap();
    }
    engine.set_book_order(places).unwrap();
    engine.commit().unwrap();
}

/// Replace one book, as the application reindexes a book that changed.
fn replace_book(engine: &mut SearchEngine, book: Book) {
    engine.delete_documents_by_file_path(book.2).unwrap();
    add_books(engine, &[book]);
}

/// An empty index whose `chunkKey` column counts as absent: this engine's schema, and
/// metadata that records no recipe for the column, as for one written under another recipe.
fn index_without_column(dir: &Path) {
    let probe = TempDir::new().unwrap();
    drop(SearchEngine::new(probe.path().to_str().unwrap()));
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(probe.path().join("meta.json")).unwrap())
            .unwrap();
    let schema: tantivy::schema::Schema = serde_json::from_value(meta["schema"].clone()).unwrap();
    tantivy::Index::create_in_dir(dir, schema).unwrap();
    let index_metadata: serde_json::Value = serde_json::from_slice(
        &std::fs::read(probe.path().join("otzaria_index_meta.json")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("otzaria_index_meta.json"),
        serde_json::json!({
            "format": "otzaria-search-index",
            "schema_version": index_metadata["schema_version"],
            "engine_version": "0.9.0",
            "tantivy_version": "0.26.2",
            "created_at_unix_seconds": 0
        })
        .to_string(),
    )
    .unwrap();
}

/// Bookkeeping files of a directory: what a tool that writes into it would add.
fn bookkeeping(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json") || name.starts_with('.'))
        .collect()
}

/// Build the library the way a release does — the lexical index, closed, then a base
/// package built from it — and install it as a device installs a release.
fn build_library() -> Library {
    build_library_of(&default_books(), false)
}

/// [`build_library`] of `books`, into an index without the column when `without_column`
/// asks.
fn build_library_of(books: &[Book], without_column: bool) -> Library {
    build_library_under(books, without_column, production_chunking())
}

fn build_library_under(
    books: &[Book],
    without_column: bool,
    chunking: otzaria_semantic_search::semantic::chunker::ChunkerConfig,
) -> Library {
    let root = TempDir::new().unwrap();
    let index = root.path().join("tantivy");
    let work = root.path().join("work");
    std::fs::create_dir_all(&index).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    if without_column {
        index_without_column(&index);
    }
    add_books(&mut SearchEngine::new(index.to_str().unwrap()), books);

    let model_file = mock::write_stub_onnx_package(&work.join("model"));
    let model = mock_model(&model_file, &chunking);
    std::fs::write(
        work.join("model.json"),
        serde_json::to_vec_pretty(&model).unwrap(),
    )
    .unwrap();
    std::fs::write(
        work.join("chunking.json"),
        serde_json::to_vec_pretty(&chunking).unwrap(),
    )
    .unwrap();

    let vectors = root.path().join("vectors");
    let package = root.path().join("package");
    let index_before = bookkeeping(&index);
    build_package(
        &index,
        &work,
        &model_file,
        LIBRARY_VERSION,
        RELEASE_TAG,
        &package,
        Some(&vectors),
    );
    assert_eq!(
        bookkeeping(&index),
        index_before,
        "a vector set needs nothing written into the lexical index"
    );

    Library {
        _root: root,
        index,
        work,
        package,
        vectors,
        model_file,
        model,
    }
}

/// The stand-in's identity under `chunking`, the one this build keys the index's lines
/// under. The stand-in embeds a bag of words, so a query still ranks first the line whose
/// words it repeats, role prefixes aside.
fn mock_model(
    model_file: &Path,
    chunking: &otzaria_semantic_search::semantic::chunker::ChunkerConfig,
) -> ModelIdentity {
    ModelIdentity {
        family_id: "test-mock@0000000".to_string(),
        tokenizer_checksum: mock::stub_tokenizer_checksum(),
        embedding_dim: 64,
        pooling: "in-graph".to_string(),
        max_tokens: 512,
        // Hash mock has no tokenizer/cap override. The real 128/512 ONNX
        // role-cap contract is checked separately with the published graph.
        query_max_tokens: None,
        embedding_text_version: chunking.embedding_text_version,
        normalization_version: chunking.normalization_version,
        chunking_identity: chunking.identity(),
        query_packages: vec![ModelPackage {
            checksum: validate_onnx_package(model_file)
                .unwrap()
                .checksum()
                .to_string(),
            quantization: "int8".to_string(),
        }],
    }
}

/// A base package of `index` as library version `library_version`, written to `out`, and
/// installed into `install` by the build binary when given.
fn build_package(
    index: &Path,
    work: &Path,
    model_file: &Path,
    library_version: u32,
    release_tag: &str,
    out: &Path,
    install: Option<&Path>,
) {
    let library_version = library_version.to_string();
    let mut args = vec![
        "--index",
        index.to_str().unwrap(),
        "--library-version",
        library_version.as_str(),
        "--release-tag",
        release_tag,
        "--model",
        work.join("model.json").to_str().unwrap(),
        "--model-file",
        model_file.to_str().unwrap(),
        "--chunking",
        work.join("chunking.json").to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--created-at",
        "2026-10-01T00:00:00Z",
        "--allow-non-semantic",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    if let Some(install) = install {
        args.extend([
            "--install".to_string(),
            install.to_string_lossy().into_owned(),
        ]);
    }
    let built = Command::new(env!("CARGO_BIN_EXE_build_semantic_artifact"))
        .args(&args)
        .output()
        .expect("the build binary runs");
    assert!(
        built.status.success(),
        "build failed:\n{}\n{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
}

fn search(
    engine: &SearchEngine,
    query: &str,
    facets: &[&str],
    mode: SemanticRetrievalMode,
) -> SemanticSearchResponse {
    engine
        .search_semantic(
            query.to_string(),
            facets.iter().map(|facet| facet.to_string()).collect(),
            10,
            0,
            SemanticLexicalMode::Exact,
            0,
            mode,
            None,
            false,
            false,
            None,
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap()
}

/// The semantic-only results of `query`, as (book, line text, ordinal).
fn semantic_lines(
    engine: &SearchEngine,
    query: &str,
    facets: &[&str],
) -> Vec<(String, String, u64)> {
    let response = search(engine, query, facets, SemanticRetrievalMode::SemanticOnly);
    assert!(
        response.semantic_available,
        "{:?}",
        response.fallback_reason
    );
    response
        .results
        .into_iter()
        .map(|result| (result.file_path, result.snippet_html, result.segment))
        .collect()
}

fn open_refusal(engine: &SearchEngine, input: SemanticArtifactInput) -> SemanticError {
    match engine.open_semantic_artifact(input) {
        Ok(status) => panic!(
            "the vector set must be refused, and opened: {:?}",
            status.model_id
        ),
        Err(error) => error,
    }
}

/// The refusal's kind and field, which an application branches on, and nothing left open:
/// every refusal leaves the engine as it was.
fn assert_refused(
    engine: &SearchEngine,
    error: &SemanticError,
    kind: SemanticErrorKind,
    field: Option<&str>,
) {
    assert_eq!(error.kind, kind, "{}", error.message);
    assert_eq!(error.field.as_deref(), field, "{}", error.message);
    assert!(
        !engine.semantic_status().enabled,
        "a refusal leaves no session open"
    );
}

/// The set opens against the index it was built from, and reports itself.
#[test]
fn an_installed_vector_set_opens_and_reports_itself() {
    let library = build_library();
    let engine = library.engine();

    let status = engine
        .open_semantic_artifact(library.input())
        .expect("the installed set opens");
    assert!(
        status.enabled && status.available,
        "{:?}",
        status.last_error
    );
    assert_eq!(status.embedding_backend.as_deref(), Some("mock-hash-v1"));
    assert_eq!(status.vector_count, EMBEDDED);
    assert_eq!(status.indexed_book_count, 2);
    assert_eq!(status.needs_full_reindex, None);
    assert!(status.vectors_persisted, "a set's vectors are on disk");
    assert_eq!(status.state, SemanticState::Ready);
    assert_eq!((status.last_error, status.error_kind), (None, None));
    assert_eq!(status.model_id, library.model.family_id);

    // Opening again with the same inputs changes nothing.
    let again = engine.open_semantic_artifact(library.input()).unwrap();
    assert_eq!(again.vector_count, EMBEDDED);
}

#[test]
fn smart_placeholders_embed_canonically_and_keep_unembedded_personal_matches() {
    use search_engine::api::search_engine::SemanticHighlightTarget;
    let clause = "תחילת דוגמה \u{05d9}\u{05d4}\u{05d5}\u{05d4} מילה נוספת וביאור מפורט";
    let canonical = format!("{clause}. משפט אחר לחלוטין שמתאר תוכן נוסף בסוף הדוגמה");
    let placeholder = canonical.replace("\u{05d9}\u{05d4}\u{05d5}\u{05d4}", "יקוק");
    let library = build_library_of(
        &[("original", "/official", GENESIS, 0, canonical.clone())],
        false,
    );
    let mut engine = library.engine();
    engine
        .add_text_book(
            "personal".to_string(),
            "/personal".to_string(),
            "/books/personal.txt".to_string(),
            placeholder.clone(),
            None,
            TextStorage::InIndex,
            None,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    engine.open_semantic_artifact(library.input()).unwrap();

    let semantic = search(
        &engine,
        &placeholder,
        &[],
        SemanticRetrievalMode::SemanticOnly,
    );
    assert!(semantic.semantic_available);
    assert!(semantic.fallback_kind.is_none());
    assert_eq!(semantic.lexical_total_count, 2);
    let hit = semantic
        .results
        .iter()
        .find(|hit| hit.file_path == GENESIS)
        .unwrap();
    let canonical_response = search(
        &engine,
        &canonical,
        &[],
        SemanticRetrievalMode::SemanticOnly,
    );
    assert!(canonical_response.semantic_available);
    assert!(canonical_response.fallback_kind.is_none());
    // The raw queries retain distinct lexical/session semantics. The mock hashes
    // different query and passage role prefixes, so compare the query-side scores
    // directly instead of assuming an identical passage must have cosine 1.
    assert_eq!(canonical_response.lexical_total_count, 1);
    let canonical_hit = canonical_response
        .results
        .iter()
        .find(|hit| hit.file_path == GENESIS)
        .unwrap();
    assert_eq!(
        hit.semantic_score.unwrap(),
        canonical_hit.semantic_score.unwrap()
    );
    for lexical in [SemanticLexicalMode::Exact, SemanticLexicalMode::Fuzzy] {
        for mode in [
            SemanticRetrievalMode::Hybrid,
            SemanticRetrievalMode::LexicalOnly,
        ] {
            let response = engine
                .search_semantic(
                    placeholder.clone(),
                    vec![],
                    10,
                    0,
                    lexical,
                    0,
                    mode,
                    None,
                    false,
                    false,
                    None,
                    &SemanticCancellationToken::new(),
                    None,
                )
                .unwrap();
            assert_eq!(response.lexical_total_count, 2);
            let personal = response
                .results
                .iter()
                .find(|hit| hit.file_path == "/books/personal.txt")
                .unwrap();
            assert!(personal.source == SemanticResultSource::Lexical);
            assert!(personal.is_highlighted, "{}", personal.snippet_html);
            assert!(response
                .results
                .iter()
                .any(|hit| hit.file_path == GENESIS && hit.lexical_score.is_some()));
        }
    }

    let target = || {
        vec![SemanticHighlightTarget {
            file_path: GENESIS.to_string(),
            id: hit.id,
            window: hit.matched_window,
        }]
    };
    let token = SemanticCancellationToken::new();
    let canonical_mark = engine
        .semantic_passage_highlights(clause.to_string(), target(), &token)
        .unwrap();
    let placeholder_mark = engine
        .semantic_passage_highlights(
            clause.replace("\u{05d9}\u{05d4}\u{05d5}\u{05d4}", "יקוק"),
            target(),
            &token,
        )
        .unwrap();
    assert!(canonical_mark[0].is_highlighted);
    assert!(canonical_mark[0].span_score.is_some());
    assert!(placeholder_mark[0].is_highlighted);
    assert_eq!(
        placeholder_mark[0].snippet_html,
        canonical_mark[0].snippet_html
    );
    assert_eq!(placeholder_mark[0].span_score, canonical_mark[0].span_score);
}

/// A model-identity field, and one edit of it alone.
type IdentityEdit = (&'static str, fn(&mut ModelIdentity));

/// Fields the set records, and the package and tokenizer the model file has instead: a
/// disagreement in either kind is refused by name, and leaves nothing open.
#[test]
fn a_model_identity_other_than_the_sets_is_refused_by_name() {
    let library = build_library();
    let engine = library.engine();

    let edits: [IdentityEdit; 2] = [
        ("model.family_id", |m| {
            m.family_id = "another-model@0000000".to_string()
        }),
        ("model.chunking_identity", |m| m.chunking_identity ^= 1),
    ];
    for (field, edit) in edits {
        let mut model = library.model.clone();
        edit(&mut model);
        let error = open_refusal(
            &engine,
            library.input_with_identity(serde_json::to_string(&model).unwrap()),
        );
        assert!(error.message.contains(field), "{field}: {}", error.message);
        // A set built for another model; `field` is the path the message names.
        assert_refused(
            &engine,
            &error,
            SemanticErrorKind::ArtifactIncompatible,
            Some(field),
        );
    }

    // Not compared with the set by the sidecar, which takes them from the model file: an
    // identity file that disagrees with the model describes other weights, and `field` is
    // the identity file's own key.
    let edits: [IdentityEdit; 2] = [
        ("query_packages", |m| {
            m.query_packages[0].checksum = "0".repeat(64)
        }),
        ("tokenizer_checksum", |m| {
            m.tokenizer_checksum = "0".repeat(64)
        }),
    ];
    for (field, edit) in edits {
        let mut model = library.model.clone();
        edit(&mut model);
        let error = open_refusal(
            &engine,
            library.input_with_identity(serde_json::to_string(&model).unwrap()),
        );
        let message = &error.message;
        assert!(
            message.contains(field) && message.contains("describes other weights"),
            "{message}"
        );
        assert_refused(
            &engine,
            &error,
            SemanticErrorKind::ModelIdentityMismatch,
            Some(field),
        );
    }

    let error = open_refusal(&engine, library.input_with_identity("{".to_string()));
    assert!(
        error.message.contains("not a model identity"),
        "{}",
        error.message
    );
    assert_refused(
        &engine,
        &error,
        SemanticErrorKind::InvalidInput,
        Some("model_identity_json"),
    );

    let status = engine
        .open_semantic_artifact(library.input())
        .expect("no refused identity left a session behind");
    assert!(status.available);
}

/// The set is read-only on the device: every call that would build vectors is refused by
/// name, and the session keeps serving.
#[test]
fn every_build_side_call_on_an_opened_set_is_refused_as_read_only() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    let book = SemanticBookInput {
        source_book_key: GENESIS.to_string(),
        title: "בראשית".to_string(),
        content_fingerprint: 1,
        is_pdf: false,
        topics: "/מקרא/תורה".to_string(),
        extra_facets: Vec::new(),
        lines: vec![SemanticBookLineInput {
            line_id: 1,
            section_id: 1,
            text: "ויאמר אלהים יהי אור ויהי אור".to_string(),
            line_hash: 1,
            reference: "בראשית א".to_string(),
            segment: 0,
        }],
    };
    let refusals = [
        (
            "semantic_index_books",
            engine.semantic_index_books(vec![book]).err(),
        ),
        (
            "remove_semantic_books",
            engine
                .remove_semantic_books(vec![GENESIS.to_string()])
                .err(),
        ),
        ("reset_semantic_index", engine.reset_semantic_index().err()),
        ("semantic_index_diff", engine.semantic_index_diff().err()),
    ];
    for (call, refusal) in refusals {
        let error = refusal.unwrap_or_else(|| panic!("{call} succeeded"));
        assert!(
            error.message.contains("read-only"),
            "{call}: {}",
            error.message
        );
        assert_eq!(error.kind, SemanticErrorKind::ReadOnlySession, "{call}");
        assert_eq!(error.field, None, "{call}");
    }

    let error = match engine.configure_semantic(dev_config(&library, &library.index)) {
        Ok(_) => panic!("configure_semantic must not replace an opened set"),
        Err(error) => error,
    };
    assert!(
        error.message.contains("prebuilt semantic artifact is open"),
        "{}",
        error.message
    );
    assert_eq!(error.kind, SemanticErrorKind::SessionConflict);

    let status = engine.semantic_status();
    assert!(status.available, "the refusals left the session serving");
    assert_eq!(status.state, SemanticState::Ready);
}

/// A development session over the stub model, rooted in `dir`.
fn dev_config(library: &Library, dir: &Path) -> SemanticConfigInput {
    SemanticConfigInput {
        root_dir: dir.join("semantic").to_string_lossy().into_owned(),
        model_path: library.model_file.to_string_lossy().into_owned(),
        model_id: "test-mock".to_string(),
        embedding_dim: 64,
        pooling: "in-graph".to_string(),
        max_tokens: 512,
        model_quantization: "int8".to_string(),
        embedding_text_version: 1,
        onnx_runtime_path: None,
    }
}

/// A session opened by `configure_semantic` is not silently replaced by a vector set.
#[test]
fn a_vector_set_does_not_replace_a_session_built_on_the_device() {
    let library = build_library();
    let mut engine = library.engine();
    let semantic_root = TempDir::new().unwrap();
    engine
        .configure_semantic(dev_config(&library, semantic_root.path()))
        .unwrap();

    let error = open_refusal(&engine, library.input());
    assert!(
        error.message.contains("configure_semantic"),
        "{}",
        error.message
    );
    assert_eq!(error.kind, SemanticErrorKind::SessionConflict);
    assert_eq!(
        engine.semantic_status().state,
        SemanticState::Empty,
        "the session built on the device is still the open one, with nothing indexed"
    );

    engine.disable_semantic();
    assert!(
        engine
            .open_semantic_artifact(library.input())
            .unwrap()
            .available
    );
}

/// The runtime path and the scan's threads on the application's own path. No identity field
/// reads either, so the stand-in, which loads nothing, opens the set whatever they say. A
/// repeat is compared on them: the process keeps the first runtime it loads, and a scan's
/// threads are the session's. The same values are a repeat; others are refused naming them.
/// An empty runtime path and zero threads are refused before anything opens.
#[test]
fn a_runtime_path_and_scan_threads_are_compared_on_a_repeat() {
    let library = build_library();
    let mut engine = library.engine();
    let with = |path: Option<&Path>, threads: Option<u32>| SemanticArtifactInput {
        onnx_runtime_path: path.map(|path| path.to_string_lossy().into_owned()),
        scan_threads: threads,
        ..library.input()
    };
    let bundled = library
        .index
        .join("Frameworks")
        .join("libonnxruntime.dylib");

    let status = engine
        .open_semantic_artifact(with(Some(&bundled), Some(2)))
        .expect("neither the runtime path nor the threads are part of the set's identity");
    assert!(status.available, "{:?}", status.last_error);
    let again = engine
        .open_semantic_artifact(with(Some(&bundled), Some(2)))
        .expect("the same inputs are a repeat");
    assert_eq!(again.state, SemanticState::Ready);

    let elsewhere = library.index.join("libonnxruntime.dylib");
    for (changed, threads, field) in [
        (None, Some(2), "onnx_runtime_path"),
        (Some(elsewhere.as_path()), Some(2), "onnx_runtime_path"),
        (Some(bundled.as_path()), Some(3), "scan_threads"),
        (Some(bundled.as_path()), None, "scan_threads"),
    ] {
        let error = match engine.open_semantic_artifact(with(changed, threads)) {
            Ok(_) => panic!("{changed:?} {threads:?}: other inputs must not pass for a repeat"),
            Err(error) => error,
        };
        assert_eq!(error.kind, SemanticErrorKind::SessionConflict, "{field}");
        assert!(
            error.message.contains(&format!("and {field} changed")),
            "{}",
            error.message
        );
    }
    assert_eq!(engine.semantic_status().state, SemanticState::Ready);

    engine.disable_semantic();
    for (input, field) in [
        (
            SemanticArtifactInput {
                onnx_runtime_path: Some(String::new()),
                ..library.input()
            },
            "onnx_runtime_path",
        ),
        (with(None, Some(0)), "scan_threads"),
    ] {
        let error = open_refusal(&engine, input);
        assert_refused(
            &engine,
            &error,
            SemanticErrorKind::InvalidInput,
            Some(field),
        );
    }
}

/// Nothing at the directory, and a directory with nothing installed in it: either way there
/// is no set to open, which is not the same as a damaged one.
#[test]
fn a_missing_vector_set_is_missing_and_not_corrupt() {
    let library = build_library();
    let engine = library.engine();
    let empty = TempDir::new().unwrap();

    for vectors_dir in [library.vectors.join("absent"), empty.path().to_path_buf()] {
        let error = open_refusal(
            &engine,
            SemanticArtifactInput {
                vectors_dir: vectors_dir.to_string_lossy().into_owned(),
                ..library.input()
            },
        );
        assert_refused(&engine, &error, SemanticErrorKind::ArtifactMissing, None);
    }
}

/// A set whose pointer to its live generation, or whose segment, is damaged: the vectors to
/// download again.
#[test]
fn a_damaged_vector_set_is_corrupt() {
    type Damage = (&'static str, fn(&Path));
    let damages: [Damage; 2] = [
        ("garbled CURRENT and PREVIOUS", |vectors| {
            for pointer in ["CURRENT", "PREVIOUS"] {
                std::fs::write(vectors.join(pointer), "not a pointer").unwrap();
            }
        }),
        // A byte inside the header, which its CRC covers.
        ("flipped segment byte", |vectors| {
            for entry in std::fs::read_dir(vectors.join("segments")).unwrap() {
                let path = entry.unwrap().path();
                let mut bytes = std::fs::read(&path).unwrap();
                bytes[100] ^= 0xff;
                std::fs::write(&path, bytes).unwrap();
            }
        }),
    ];
    for (damage, apply) in damages {
        let library = build_library();
        apply(&library.vectors);

        let engine = library.engine();
        let error = open_refusal(&engine, library.input());
        assert_eq!(
            error.kind,
            SemanticErrorKind::ArtifactCorrupt,
            "{damage}: {}",
            error.message
        );
        assert_refused(&engine, &error, SemanticErrorKind::ArtifactCorrupt, None);
    }
}

/// The model this device embeds queries with: absent, a package whose graph is not a
/// model, and a graph without the tokenizer its package needs. Each is a different file to
/// install.
#[test]
fn a_missing_or_unusable_model_is_named_by_kind() {
    let library = build_library();
    let engine = library.engine();
    let work = TempDir::new().unwrap();

    let absent = work.path().join("absent").join("model.onnx");
    // The tokenizer is checked first, so the package has one, and only the graph is wrong.
    let garbage = mock::write_stub_onnx_package(&work.path().join("garbage"));
    std::fs::write(&garbage, b"not a model").unwrap();
    // A graph alone: the tokenizer is looked for beside it, and is not there.
    let graph = mock::write_stub_onnx_package(&work.path().join("graph-alone"));
    std::fs::remove_file(graph.with_file_name("tokenizer.json")).unwrap();

    for (model_path, kind) in [
        (&absent, SemanticErrorKind::ModelMissing),
        (&garbage, SemanticErrorKind::ModelInvalid),
        (&graph, SemanticErrorKind::TokenizerMissing),
    ] {
        let error = open_refusal(
            &engine,
            SemanticArtifactInput {
                model_path: model_path.to_string_lossy().into_owned(),
                ..library.input()
            },
        );
        assert!(
            error
                .message
                .contains(&*model_path.parent().unwrap().to_string_lossy()),
            "{kind:?}: {}",
            error.message
        );
        assert_refused(&engine, &error, kind, None);
    }
}

/// A model path that names no ONNX graph, a GGUF among them, is refused by its name before
/// anything is opened: a model to replace, about `model_path`, with the sidecar's message.
#[test]
fn a_model_that_is_not_an_onnx_graph_is_invalid_and_named() {
    let library = build_library();
    let engine = library.engine();
    let work = TempDir::new().unwrap();
    let gguf = work.path().join("model.gguf");
    std::fs::write(&gguf, b"GGUF").unwrap();

    let error = open_refusal(
        &engine,
        SemanticArtifactInput {
            model_path: gguf.to_string_lossy().into_owned(),
            ..library.input()
        },
    );
    assert!(
        error.message.contains("GGUF support was removed"),
        "{}",
        error.message
    );
    assert_refused(
        &engine,
        &error,
        SemanticErrorKind::ModelInvalid,
        Some("model_path"),
    );
}

/// Values in the installation's own identity that no build could serve are the caller's
/// input to fix, and the message is the one the sidecar's own refusal of them has.
#[test]
fn an_identity_value_no_build_serves_is_invalid_input() {
    let library = build_library();
    let engine = library.engine();

    // The field the refusal names, if it names one, what its message says, and the edit.
    type Refused = (Option<&'static str>, &'static str, fn(&mut ModelIdentity));
    let edits: [Refused; 3] = [
        (
            Some("embedding_text_version"),
            "embedding_text_version is 99",
            |m| m.embedding_text_version = 99,
        ),
        (Some("pooling"), "last_token", |m| {
            m.pooling = "last_token".to_string()
        }),
        (None, "max_tokens is 1", |m| m.max_tokens = 1),
    ];
    for (field, named, edit) in edits {
        let mut model = library.model.clone();
        edit(&mut model);
        let error = open_refusal(
            &engine,
            library.input_with_identity(serde_json::to_string(&model).unwrap()),
        );
        assert!(
            error
                .message
                .starts_with("failed to open the semantic vectors at")
                && error.message.contains(named),
            "{named}: {}",
            error.message
        );
        assert_refused(&engine, &error, SemanticErrorKind::InvalidInput, field);
    }
}

/// The whole path: installed, opened, searched both ways, and every result a line of this
/// index, hydrated from it.
#[test]
fn an_opened_set_answers_with_live_lines() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    // Semantic-only: the one line the query repeats comes back first, hydrated from this
    // index.
    let response = search(
        &engine,
        PROBE_LINE,
        &[],
        SemanticRetrievalMode::SemanticOnly,
    );
    assert_eq!(response.executed_mode, SemanticExecutedMode::SemanticOnly);
    assert!(
        response.semantic_available,
        "{:?}",
        response.fallback_reason
    );
    assert_eq!(response.fallback_kind, None);
    let top = response.results.first().expect("a semantic hit");
    assert_eq!(top.source, SemanticResultSource::Semantic);
    assert!(!top.needs_hydration);
    assert_eq!(top.snippet_html, PROBE_LINE);
    assert_eq!(top.file_path, GENESIS);
    assert_eq!(top.segment, 3);
    let stored = engine
        .get_document_by_id(top.id)
        .unwrap()
        .expect("the hit's id names a line of this index");
    assert_eq!(stored.text, PROBE_LINE);

    // Hybrid: both halves reach fusion, and the line both found is marked as such.
    let response = search(&engine, PROBE_LINE, &[], SemanticRetrievalMode::Hybrid);
    assert_eq!(response.executed_mode, SemanticExecutedMode::Hybrid);
    assert!(
        response.fallback_reason.is_none(),
        "{:?}",
        response.fallback_reason
    );
    let top = response.results.first().expect("a fused hit");
    assert_eq!(top.id, stored.id);
    assert_eq!(top.source, SemanticResultSource::Both);
}

/// Nothing goes stale: a commit after opening leaves the set serving, and its lines are
/// the index's as they are now.
#[test]
fn a_commit_after_opening_leaves_the_set_serving() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    add_books(
        &mut engine,
        &[(
            "ספר נוסף",
            "/אחר",
            "/books/another.txt",
            2,
            "שורה שלא הייתה בספרייה כשהווקטורים נבנו ממנה".to_string(),
        )],
    );

    let status = engine.semantic_status();
    assert_eq!(status.state, SemanticState::Ready);
    assert!(status.available);
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &[]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 3))
    );
}

/// A line pushed down by one inserted above it is found where it moved, by its key.
#[test]
fn a_line_inserted_above_is_found_where_it_moved() {
    for without_column in [false, true] {
        let library = build_library_of(&default_books(), without_column);
        let mut engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        replace_book(
            &mut engine,
            (
                "בראשית",
                "/מקרא/תורה",
                GENESIS,
                0,
                format!("שורה חדשה בראש הספר שלא הייתה בו קודם\n{GENESIS_TEXT}"),
            ),
        );

        assert_eq!(
            semantic_lines(&engine, PROBE_LINE, &[]).first(),
            Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 4)),
            "without column: {without_column}"
        );
    }
}

/// What a legacy anchor-family set cannot find without a `chunkKey` column this build uses: a line the set recorded, once it is more than 16 lines from there, and a text that
/// moved to another book, filtered or not. The same changes are found with the column (the
/// tests around this one).
#[test]
fn a_legacy_anchor_set_without_the_column_finds_a_line_only_near_its_recorded_hint() {
    let library = build_library_under(&default_books(), true, production_chunking().anchor());
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let probe_found = |engine: &SearchEngine, facets: &[&str]| {
        semantic_lines(engine, PROBE_LINE, facets)
            .iter()
            .any(|(_, text, _)| text == PROBE_LINE)
    };
    assert!(probe_found(&engine, &[]), "where the set recorded it");

    // Forty lines inserted above it: beyond the 16 recomputed around the hint.
    let above: Vec<String> = (0..40)
        .map(|n| format!("שורה חדשה בראש הספר מספר {n} ארוכה דיה לעמוד לבדה"))
        .collect();
    replace_book(
        &mut engine,
        (
            "בראשית",
            "/מקרא/תורה",
            GENESIS,
            0,
            format!("{}\n{GENESIS_TEXT}", above.join("\n")),
        ),
    );
    assert!(!probe_found(&engine, &[]), "a line moved beyond reach");

    // The text left its book for one of another category.
    replace_book(
        &mut engine,
        (
            "בראשית",
            "/מקרא/תורה",
            GENESIS,
            0,
            "בראשית ברא אלהים את השמים ואת הארץ".to_owned(),
        ),
    );
    add_books(
        &mut engine,
        &[("חדש", "/חדש", "/books/new.txt", 2, PROBE_LINE.to_owned())],
    );
    assert!(
        !probe_found(&engine, &[]),
        "a text in another book, unfiltered"
    );
    assert!(
        !probe_found(&engine, &["/חדש"]),
        "a text in another book, under its filter"
    );
}

/// New occurrence metadata enables a complete book search by its parent anchor even
/// when the index has no compatible column. This capability belongs to the v2 family;
/// legacy anchor-family records retain their bounded text fallback above.
#[test]
fn a_window_family_anchor_without_the_column_is_found_after_a_far_shift() {
    let library = build_library_of(&default_books(), true);
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let above = (0..40)
        .map(|n| format!("שורה חדשה בראש הספר מספר {n} ארוכה דיה לעמוד לבדה"))
        .collect::<Vec<_>>()
        .join("\n");
    replace_book(
        &mut engine,
        (
            "בראשית",
            "/מקרא/תורה",
            GENESIS,
            0,
            format!("{above}\n{GENESIS_TEXT}"),
        ),
    );
    for facets in [&[][..], &["/מקרא"][..]] {
        let found = semantic_lines(&engine, PROBE_LINE, facets);
        assert!(
            found.iter().any(|(book, text, ordinal)| book == GENESIS
                && text == PROBE_LINE
                && *ordinal == 43),
            "the v2 anchor is found across the book without a column: {found:?}"
        );
    }
}

/// A text that left its book for another is found in the other one: the column is passed
/// over once for every hit its own books no longer hold.
#[test]
fn a_text_moved_to_another_book_is_found_there() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    engine.delete_documents_by_file_path(BERACHOT).unwrap();
    add_books(
        &mut engine,
        &[(
            "משנה ברכות, מהדורה אחרת",
            "/משנה/זרעים",
            "/books/berachot-2.txt",
            5,
            format!("פתיחה למהדורה האחרת ארוכה דיה\n{BERACHOT_TEXT}"),
        )],
    );

    assert_eq!(
        semantic_lines(&engine, BERACHOT_TEXT, &[]).first(),
        Some(&(
            "/books/berachot-2.txt".to_string(),
            BERACHOT_TEXT.to_string(),
            1
        ))
    );
}

/// A line that is gone, and a short line whose neighbour changed, are not shown for the
/// vector of what they were: neither text is in the index any more.
#[test]
fn a_line_that_is_gone_or_whose_context_changed_is_not_shown() {
    // The middle line is short, so its vector is of it and its neighbours.
    let short = "ויהי ערב ויהי";
    let first = "שורה ראשונה ארוכה דיה לעמוד לבדה";
    let third = "שורה שלישית ארוכה דיה לעמוד לבדה";
    let embedded = format!("{first} {short} {third}");
    let book: Book = (
        "ספר קצרות",
        "/בדיקה",
        "/books/short.txt",
        2,
        format!("{first}\n{short}\n{third}"),
    );
    let mut books = default_books();
    books.push(book.clone());
    let library = build_library_of(&books, false);
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    assert_eq!(
        semantic_lines(&engine, &embedded, &[]).first(),
        Some(&("/books/short.txt".to_string(), embedded.clone(), 1)),
        "the short line is found, and shown, by its text and its neighbours'"
    );

    replace_book(
        &mut engine,
        (
            book.0,
            book.1,
            book.2,
            book.3,
            format!("{first}\n{short}\nשורה שלישית אחרת לגמרי מזו שהייתה"),
        ),
    );
    assert!(
        !semantic_lines(&engine, &embedded, &[])
            .iter()
            .any(|(path, _, segment)| path == "/books/short.txt" && *segment == 1),
        "the short line's text is now of other neighbours"
    );

    engine.delete_documents_by_file_path(GENESIS).unwrap();
    engine.commit().unwrap();
    assert!(
        !semantic_lines(&engine, PROBE_LINE, &[])
            .iter()
            .any(|(_, text, _)| text == PROBE_LINE),
        "a deleted line is not shown"
    );
}

/// One text in two books is one vector, resolved in both books, each line once.
#[test]
fn a_text_in_two_books_resolves_in_both() {
    let mut books = default_books();
    books.push((
        "בראשית, עותק",
        "/מקרא/תורה",
        "/books/genesis-copy.txt",
        2,
        GENESIS_TEXT.to_string(),
    ));
    let library = build_library_of(&books, false);
    let engine = library.engine();
    let status = engine.open_semantic_artifact(library.input()).unwrap();
    assert_eq!(
        status.vector_count, EMBEDDED,
        "a repeated text is one vector"
    );

    let lines = semantic_lines(&engine, PROBE_LINE, &[]);
    let found: BTreeSet<&str> = lines
        .iter()
        .filter(|(_, text, _)| text == PROBE_LINE)
        .map(|(book, _, _)| book.as_str())
        .collect();
    assert_eq!(found, BTreeSet::from([GENESIS, "/books/genesis-copy.txt"]));
    assert_eq!(
        lines
            .iter()
            .filter(|(_, text, _)| text == PROBE_LINE)
            .count(),
        2,
        "each line once"
    );
}

/// One page of `query` in `mode`, grouped by `grouping`.
fn search_page(
    engine: &SearchEngine,
    query: &str,
    limit: u32,
    offset: u32,
    mode: SemanticRetrievalMode,
    grouping: Option<SemanticGroupingMode>,
) -> SemanticSearchResponse {
    engine
        .search_semantic(
            query.to_string(),
            Vec::new(),
            limit,
            offset,
            SemanticLexicalMode::Exact,
            0,
            mode,
            grouping,
            false,
            false,
            None,
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap()
}

/// A passage the book holds in two sections is one vector with one record — a set records a
/// text once per book, at its first line — and each line that holds it is a line of its
/// own: two results without grouping, two groups by section, one group of two by text, and
/// one result on each of two pages of one. The same from the column and, in an index without
/// it, from the text.
#[test]
fn a_passage_repeated_in_one_book_is_a_result_for_each_occurrence() {
    let books = vec![(
        "בראשית",
        "/מקרא/תורה",
        GENESIS,
        0,
        format!("<h2>פרק א</h2>\n{PROBE_LINE}\n<h2>פרק ב</h2>\n{PROBE_LINE}"),
    )];
    for without_column in [false, true] {
        let library = build_library_of(&books, without_column);
        let engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        let semantic_only = SemanticRetrievalMode::SemanticOnly;
        let occurrences = |response: &SemanticSearchResponse| -> Vec<(u64, u32)> {
            response
                .results
                .iter()
                .filter(|hit| hit.snippet_html == PROBE_LINE)
                .map(|hit| (hit.segment, hit.merged_count))
                .collect()
        };

        let ungrouped = search_page(&engine, PROBE_LINE, 10, 0, semantic_only, None);
        assert_eq!(
            occurrences(&ungrouped),
            vec![(1, 1), (3, 1)],
            "both sections hold the text; without column: {without_column}"
        );
        assert!(
            ungrouped.fallback_reason.is_none(),
            "{:?}",
            ungrouped.fallback_reason
        );

        // Each section's heading borrows the passage after it, so it is that section's
        // other line.
        let by_section = search_page(
            &engine,
            PROBE_LINE,
            10,
            0,
            semantic_only,
            Some(SemanticGroupingMode::SameSection),
        );
        let sections: Vec<(u64, Vec<u64>)> = by_section
            .results
            .iter()
            .filter(|hit| hit.snippet_html == PROBE_LINE)
            .map(|hit| {
                (
                    hit.segment,
                    hit.merged.iter().map(|sibling| sibling.segment).collect(),
                )
            })
            .collect();
        assert_eq!(sections, vec![(1, vec![0]), (3, vec![2])]);

        let by_text = search_page(
            &engine,
            PROBE_LINE,
            10,
            0,
            semantic_only,
            Some(SemanticGroupingMode::IdenticalText),
        );
        let group = by_text
            .results
            .iter()
            .find(|hit| hit.snippet_html == PROBE_LINE)
            .expect("the repeated text is a group");
        assert_eq!(group.merged_count, 2);
        assert_eq!(group.merged.len(), 1);
        assert_eq!(
            [group.segment, group.merged[0].segment],
            [1, 3],
            "the sibling is the other section's line"
        );

        // Paged one at a time, the same lines in the same order, none twice.
        let paged: Vec<(u64, u64)> = (0..ungrouped.results.len() as u32)
            .map(|offset| {
                let page = search_page(&engine, PROBE_LINE, 1, offset, semantic_only, None);
                assert_eq!(page.results.len(), 1, "offset {offset}");
                (page.results[0].id, page.results[0].segment)
            })
            .collect();
        let whole: Vec<(u64, u64)> = ungrouped
            .results
            .iter()
            .map(|hit| (hit.id, hit.segment))
            .collect();
        assert_eq!(paged, whole);
    }
}

/// A hit's lines are capped, and the cap does not go to one book first: a passage one book
/// holds forty times and another once is one vector with a record in each, and each record
/// is a line of the hit's before any book's other lines of it are: the other book's line,
/// and 31 of the forty — whichever of the two books comes first by name, and in an index
/// without the column as from it.
#[test]
fn review_d_repeats_in_one_book_crowd_out_another_books_record() {
    let passage = "שורה חוזרת ארוכה דיה לעמוד לבדה בלי הקשר";
    let repeated = vec![passage; 40].join("\n");
    for without_column in [false, true] {
        for (many, once) in [
            ("/books/a-many.txt", "/books/z-once.txt"),
            ("/books/z-many.txt", "/books/a-once.txt"),
        ] {
            let books = vec![
                ("רבים", "/א", many, 0, repeated.clone()),
                (
                    "יחיד",
                    "/ב",
                    once,
                    1,
                    format!("שורה פותחת בספר היחיד ארוכה דיה\n{passage}"),
                ),
            ];
            let library = build_library_of(&books, without_column);
            let engine = library.engine();
            engine.open_semantic_artifact(library.input()).unwrap();
            let response = search_page(
                &engine,
                passage,
                50,
                0,
                SemanticRetrievalMode::SemanticOnly,
                None,
            );
            let of = |book: &str| -> Vec<u64> {
                response
                    .results
                    .iter()
                    .filter(|hit| hit.file_path == book && hit.snippet_html == passage)
                    .map(|hit| hit.segment)
                    .collect()
            };
            let context = format!("{many} and {once}, without column: {without_column}");
            assert_eq!(
                of(once),
                [1],
                "the other book's record is a line: {context}"
            );
            assert_eq!(
                of(many),
                (0..31).collect::<Vec<u64>>(),
                "the rest of the cap, in the book's order: {context}"
            );
        }
    }
}

/// Every line one vector resolves to scores alike, so a page shows them in the order the
/// resolver returns them — the line of each book that holds the text, then one book's
/// repeats of it — and not by id: a book first in the catalogue, whose twenty-five repeats
/// have the lowest ids, filled a page of twenty with them (R1 of the acceptance run).
/// Ungrouped, every book's line comes before any repeat; the page is the same on every
/// call, and pages of five make it up. From the column, and in an index without it from the
/// text.
#[test]
fn a_text_one_book_repeats_shows_every_books_line_before_any_repeat() {
    let passage = "שורה חוזרת ארוכה דיה לעמוד לבדה בלי הקשר";
    let many = "/books/a-many.txt";
    let others = [
        "/books/b-once.txt",
        "/books/c-once.txt",
        "/books/d-once.txt",
        "/books/e-once.txt",
    ];
    let mut books = vec![("רבים", "/א", many, 0, vec![passage; 25].join("\n"))];
    for (order, book) in (1..).zip(others) {
        books.push((
            "יחיד",
            "/ב",
            book,
            order,
            format!("שורה פותחת בספר {order} ארוכה דיה לעמוד לבדה\n{passage}"),
        ));
    }
    for without_column in [false, true] {
        let library = build_library_of(&books, without_column);
        let page = |engine: &SearchEngine, offset: u32, limit: u32| {
            let response = search_page(
                engine,
                passage,
                limit,
                offset,
                SemanticRetrievalMode::SemanticOnly,
                None,
            );
            assert!(
                response.fallback_reason.is_none(),
                "{:?}",
                response.fallback_reason
            );
            let restarted = response.session_restarted;
            let lines: Vec<(String, u64)> = response
                .results
                .into_iter()
                .map(|hit| {
                    assert_eq!(hit.snippet_html, passage);
                    (hit.file_path, hit.segment)
                })
                .collect();
            (lines, restarted)
        };
        let fresh_page = |offset: u32, limit: u32| {
            let engine = library.engine();
            engine.open_semantic_artifact(library.input()).unwrap();
            page(&engine, offset, limit)
        };
        let context = format!("without column: {without_column}");
        let (first, restarted) = fresh_page(0, 20);
        assert!(!restarted, "first page is a new search: {context}");
        assert_eq!(first.len(), 20, "{context}");
        let first_repeat = first
            .iter()
            .enumerate()
            .filter(|(_, (book, _))| book == many)
            .nth(1)
            .map(|(at, _)| at)
            .expect("the page holds the book's repeats");
        for book in others {
            let at = first
                .iter()
                .position(|(found, _)| found == book)
                .unwrap_or_else(|| panic!("{book} has its line on the page: {context}"));
            assert!(
                at < first_repeat,
                "{book}'s line, at {at}, comes before the first repeat, at {first_repeat}: \
                 {first:?}, {context}"
            );
        }
        for _ in 0..2 {
            let (again, restarted) = fresh_page(0, 20);
            assert!(!restarted, "fresh first page: {context}");
            assert_eq!(again, first, "the same page again: {context}");
        }
        // A continuation belongs to the engine that kept its first page. A fresh
        // engine cannot continue it and explicitly restarts at the first page.
        let engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        let paged: Vec<(String, u64)> = (0..4)
            .flat_map(|n| {
                let (lines, restarted) = page(&engine, 5 * n, 5);
                assert!(!restarted, "kept continuation at {}: {context}", 5 * n);
                lines
            })
            .collect();
        assert_eq!(paged, first, "pages of five: {context}");
        drop(engine);
        let (restarted_page, restarted) = fresh_page(5, 5);
        assert!(restarted, "a fresh engine has no continuation: {context}");
        assert_eq!(restarted_page, first[..5], "flagged first page: {context}");
    }
}

/// The cap is shared alike when a text left the book the set records it in: found by the
/// pass over the whole column, the first line of each book that holds it now is a line of
/// the hit's before any book's second — the other book's line and 31 of the forty, though
/// the forty come first in the index.
#[test]
fn a_moved_passage_one_book_repeats_leaves_the_other_book_its_line() {
    let passage = "שורה חוזרת ארוכה דיה לעמוד לבדה בלי הקשר";
    let opening = "שורה פותחת בספר הישן ארוכה דיה לעמוד לבדה";
    let (old, many, once) = ("/books/old.txt", "/books/many.txt", "/books/once.txt");
    let library = build_library_of(
        &[("ישן", "/א", old, 0, format!("{opening}\n{passage}"))],
        false,
    );
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    // The old book loses the passage; one new book holds it forty times, another once.
    replace_book(&mut engine, ("ישן", "/א", old, 0, opening.to_string()));
    add_books(
        &mut engine,
        &[
            ("רבים", "/ב", many, 1, vec![passage; 40].join("\n")),
            (
                "יחיד",
                "/ג",
                once,
                2,
                format!("שורה פותחת בספר היחיד ארוכה דיה\n{passage}"),
            ),
        ],
    );
    let response = search_page(
        &engine,
        passage,
        50,
        0,
        SemanticRetrievalMode::SemanticOnly,
        None,
    );
    let of = |book: &str| -> Vec<u64> {
        response
            .results
            .iter()
            .filter(|hit| hit.file_path == book && hit.snippet_html == passage)
            .map(|hit| hit.segment)
            .collect()
    };
    assert_eq!(of(once), [1], "the other book's line");
    let lines = of(many);
    assert_eq!(lines.len(), 31, "{lines:?}");
}

/// F3 of the second audit: a moved passage one new book holds 1,100 times, past the 1,024
/// places a text kept, and a later book once. That book keeps its line, filtered or not.
#[test]
fn a_moved_passage_one_book_holds_past_the_places_kept_leaves_the_other_book_its_line() {
    let passage = "שורה חוזרת ארוכה דיה לעמוד לבדה בלי הקשר";
    let opening = "שורה פותחת בספר הישן ארוכה דיה לעמוד לבדה";
    let (old, many, once) = ("/books/old.txt", "/books/many.txt", "/books/once.txt");
    let library = build_library_of(
        &[("ישן", "/א", old, 0, format!("{opening}\n{passage}"))],
        false,
    );
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    replace_book(&mut engine, ("ישן", "/א", old, 0, opening.to_string()));
    add_books(
        &mut engine,
        &[(
            "רבים",
            "/חדש/רבים",
            many,
            1,
            vec![passage; 1_100].join("\n"),
        )],
    );
    add_books(
        &mut engine,
        &[(
            "יחיד",
            "/חדש/יחיד",
            once,
            2,
            format!("שורה פותחת בספר היחיד ארוכה דיה\n{passage}"),
        )],
    );
    for facets in [vec![], vec!["/חדש"]] {
        let response = engine
            .search_semantic(
                passage.to_string(),
                facets.iter().map(|facet| facet.to_string()).collect(),
                50,
                0,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::SemanticOnly,
                None,
                false,
                false,
                None,
                &SemanticCancellationToken::new(),
                None,
            )
            .unwrap();
        assert!(
            response.fallback_reason.is_none(),
            "{:?}",
            response.fallback_reason
        );
        let of = |book: &str| -> Vec<u64> {
            response
                .results
                .iter()
                .filter(|hit| hit.file_path == book && hit.snippet_html == passage)
                .map(|hit| hit.segment)
                .collect()
        };
        assert_eq!(of(once), [1], "the other book's line, under {facets:?}");
        assert_eq!(
            of(many),
            (0..31).collect::<Vec<u64>>(),
            "the rest of the cap, in the book's order, under {facets:?}"
        );
    }
}

/// A line whose `chunkKey` column holds a vector's key and whose text is another is no line
/// of that vector's, whatever card it would be on: not a result, not a grouped sibling,
/// under any grouping and in either mode that searches semantically. The index is edited
/// below the engine, as a writer that kept a column it should have recomputed leaves it.
#[test]
fn a_line_whose_column_is_stale_is_neither_a_result_nor_a_sibling() {
    use tantivy::schema::{Facet, Value};
    use tantivy::{doc, DocAddress, Index, TantivyDocument, Term};

    let library = build_library();
    // Genesis's second line, replaced by a text of no vector's, its columns kept.
    let replaced = "והארץ היתה תהו ובהו וחשך על פני תהום רבה";
    let forged_id = {
        let index = Index::open_in_dir(&library.index).unwrap();
        for name in ["hebrew", "hebrew_vocalized"] {
            index.tokenizers().register(
                name,
                tantivy::tokenizer::TextAnalyzer::from(
                    tantivy::tokenizer::SimpleTokenizer::default(),
                ),
            );
        }
        let searcher = index.reader().unwrap().searcher();
        let schema = index.schema();
        let field = |name: &str| schema.get_field(name).unwrap();
        let address = searcher
            .segment_readers()
            .iter()
            .enumerate()
            .find_map(|(segment, reader)| {
                reader.doc_ids_alive().find_map(|doc| {
                    let address = DocAddress::new(segment as u32, doc);
                    let stored: TantivyDocument = searcher.doc(address).unwrap();
                    (stored
                        .get_first(field("textStored"))
                        .and_then(|value| value.as_str())
                        == Some(replaced))
                    .then_some(address)
                })
            })
            .expect("the line to replace");
        let columns = searcher.segment_reader(address.segment_ord).fast_fields();
        let column = |name: &str| columns.u64(name).unwrap().first(address.doc_id).unwrap();
        let id = column("id");
        let mut forged = doc!(
            field("title") => "בראשית",
            field("reference") => "",
            field("text") => "שורה זרה שאינה הטקסט שהווקטור נבנה ממנו",
            field("textStored") => "שורה זרה שאינה הטקסט שהווקטור נבנה ממנו",
            field("id") => id,
            field("segment") => 1u64,
            field("isPdf") => false,
            field("filePath") => GENESIS,
            field("topics") => Facet::from_text("/מקרא/תורה").unwrap(),
            field("contentHash") => 0u64,
            field("textHash") => 0u64,
            field("sectionOffset") => column("sectionOffset"),
            field("lineHash") => column("lineHash"),
        );
        forged.add_u64(field("chunkKey"), column("chunkKey"));
        let mut writer = index.writer(15_000_000).unwrap();
        // `id` is not indexed: a range over its column.
        let id_term = Term::from_field_u64(field("id"), id);
        writer
            .delete_query(Box::new(tantivy::query::RangeQuery::new(
                std::ops::Bound::Included(id_term.clone()),
                std::ops::Bound::Included(id_term),
            )))
            .unwrap();
        writer.add_document(forged).unwrap();
        writer.commit().unwrap();
        id
    };

    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    for mode in [
        SemanticRetrievalMode::SemanticOnly,
        SemanticRetrievalMode::Hybrid,
    ] {
        for grouping in [
            None,
            Some(SemanticGroupingMode::SameSection),
            Some(SemanticGroupingMode::IdenticalText),
        ] {
            let response = search_page(&engine, PROBE_LINE, 10, 0, mode, grouping);
            let shown: Vec<(u64, Vec<u64>)> = response
                .results
                .iter()
                .map(|hit| {
                    (
                        hit.id,
                        hit.merged.iter().map(|sibling| sibling.id).collect(),
                    )
                })
                .collect();
            assert!(
                shown
                    .iter()
                    .all(|(id, siblings)| *id != forged_id && !siblings.contains(&forged_id)),
                "{mode:?}, {grouping:?}: {shown:?}"
            );
            assert!(
                response
                    .results
                    .iter()
                    .any(|hit| hit.file_path == GENESIS && hit.segment == 3),
                "the query's own line is still found: {mode:?}, {grouping:?}"
            );
            let reason = response.fallback_reason.unwrap_or_default();
            assert!(
                reason.contains("1 semantic match(es) were not shown"),
                "{mode:?}, {grouping:?}: {reason}"
            );
        }
    }
}

/// Two books can share ids — an index updated book by book can give two the same catalogue
/// position, which a release index never has — so a grouped sibling is hydrated as the line
/// of its own book, never as whichever line has its id. Here the sibling is one lexical
/// search alone found, a line added after the vectors were built, to a book reindexed at the
/// catalogue position another book has.
#[test]
fn a_grouped_sibling_is_hydrated_from_its_own_book() {
    let order = 7;
    let other = "/books/other.txt";
    let first = "המילה המיוחדת מופיעה כאן בשורה ארוכה דיה לעמוד לבדה";
    let added = "וגם בשורה הזאת המילה המיוחדת מופיעה בשורה אחרת";
    let books = vec![
        (
            "ספר ראשון",
            "/ראשון",
            "/books/first.txt",
            order,
            "שורה ראשונה בספר הראשון ארוכה דיה לעמוד לבדה\n\
             שורה שנייה בספר הראשון ארוכה דיה גם היא\n\
             שורה שלישית בספר הראשון ארוכה דיה גם היא"
                .to_string(),
        ),
        (
            "ספר אחר",
            "/אחר",
            other,
            order + 1,
            format!("<h2>פרק</h2>\n{first}"),
        ),
    ];
    let library = build_library_of(&books, false);
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    replace_book(
        &mut engine,
        (
            "ספר אחר",
            "/אחר",
            other,
            order,
            format!("<h2>פרק</h2>\n{first}\n{added}"),
        ),
    );

    for mode in [
        SemanticRetrievalMode::Hybrid,
        SemanticRetrievalMode::LexicalOnly,
    ] {
        let response = search_page(
            &engine,
            "המילה המיוחדת",
            10,
            0,
            mode,
            Some(SemanticGroupingMode::SameSection),
        );
        let group = response
            .results
            .iter()
            .find(|hit| hit.file_path == other && hit.merged_count == 2)
            .unwrap_or_else(|| panic!("{mode:?}: the section's two lines are one group"));
        assert_eq!(group.merged.len(), 1, "{mode:?}");
        let sibling = &group.merged[0];
        assert_eq!(
            (sibling.file_path.as_str(), sibling.title.as_str()),
            (other, "ספר אחר"),
            "{mode:?}: a sibling of a section's group is of its book"
        );
        let mut lines = [group.segment, sibling.segment];
        lines.sort_unstable();
        assert_eq!(lines, [1, 2], "{mode:?}: the section's two lines");
    }
}

/// A filter admits books by what the live index says of them: a book moved to another
/// category is found under that one, and not under the one it left.
#[test]
fn a_book_moved_to_another_category_is_filtered_by_its_new_one() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    assert!(semantic_lines(&engine, PROBE_LINE, &["/מקרא/תורה"])
        .iter()
        .any(|(book, _, _)| book == GENESIS));

    replace_book(
        &mut engine,
        (
            "בראשית",
            "/אחר/קטגוריה",
            GENESIS,
            0,
            GENESIS_TEXT.to_string(),
        ),
    );
    assert!(!semantic_lines(&engine, PROBE_LINE, &["/מקרא/תורה"])
        .iter()
        .any(|(book, _, _)| book == GENESIS));
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &["/אחר/קטגוריה"]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 3))
    );
}

/// A text that left its book for one in another category is found under the filter of the
/// book it moved into, although its vector's records name only the book it left: the vector
/// is weighed besides the scan of the admitted book, and resolves in that book alone. Under
/// the filter of the book it left, it is gone. Paged one at a time, the search pages as any.
#[test]
fn a_text_moved_into_another_category_is_found_under_its_filter() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    // Genesis loses the probe line, and a book in a category of its own gains it.
    replace_book(
        &mut engine,
        (
            "בראשית",
            "/מקרא/תורה",
            GENESIS,
            0,
            "בראשית ברא אלהים את השמים ואת הארץ".to_owned(),
        ),
    );
    let new_book = "/books/new.txt";
    add_books(
        &mut engine,
        &[(
            "חדש",
            "/חדש",
            new_book,
            2,
            format!("שורה פותחת בספר החדש ארוכה דיה לעמוד\n{PROBE_LINE}"),
        )],
    );

    let unfiltered = semantic_lines(&engine, PROBE_LINE, &[]);
    assert_eq!(
        unfiltered.first(),
        Some(&(new_book.to_string(), PROBE_LINE.to_string(), 1)),
        "{unfiltered:?}"
    );
    let filtered = semantic_lines(&engine, PROBE_LINE, &["/חדש"]);
    assert_eq!(
        filtered.first(),
        Some(&(new_book.to_string(), PROBE_LINE.to_string(), 1)),
        "a live admitted book holds the text: {filtered:?}"
    );
    assert!(
        filtered.iter().all(|(book, _, _)| book == new_book),
        "the vector weighed for the moved text resolves in the admitted book it arrived in, \
         and in no book its records name: {filtered:?}"
    );
    assert!(
        !semantic_lines(&engine, PROBE_LINE, &["/מקרא/תורה"])
            .iter()
            .any(|(_, text, _)| text == PROBE_LINE),
        "the book it left holds it no more"
    );

    let filtered_page = |limit, offset| {
        engine
            .search_semantic(
                PROBE_LINE.to_string(),
                vec!["/חדש".to_string()],
                limit,
                offset,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::SemanticOnly,
                None,
                false,
                false,
                None,
                &SemanticCancellationToken::new(),
                None,
            )
            .unwrap()
    };
    let all: Vec<u64> = filtered_page(10, 0)
        .results
        .iter()
        .map(|hit| hit.id)
        .collect();
    let paged: Vec<u64> = (0..all.len() as u32)
        .flat_map(|offset| filtered_page(1, offset).results)
        .map(|hit| hit.id)
        .collect();
    assert_eq!(paged, all);
}

/// A text copied into an admitted book from a big book of another category is weighed at
/// its own score, beside the admitted books' hits, which stay exactly as they were: the
/// filtered scan is not widened by the big book, whose vectors would crowd the small book's
/// lines out of the candidate window. No line of the big book comes back under the filter.
#[test]
fn review_e_widening_crowds_out_the_admitted_books() {
    let word = |book: usize, n: usize| -> String {
        // A distinct "word" per (book, n): letters from a small counter.
        let letters: Vec<char> = "אבגדהוזחטיכלמנסעפצקרשת".chars().collect();
        let mut x = book * 100_000 + n * 7 + 13;
        let mut word = String::new();
        for _ in 0..5 {
            word.push(letters[x % letters.len()]);
            x /= letters.len();
        }
        word
    };
    let query = "אלפא ביתא גימלא דלתא";
    let a_lines: Vec<String> = (0..6)
        .map(|n| {
            format!(
                "{} {} {} {query}",
                word(1, 3 * n),
                word(1, 3 * n + 1),
                word(1, 3 * n + 2)
            )
        })
        .collect();
    let w_lines: Vec<String> = (0..400)
        .map(|n| format!("{query} {} {}", word(2, 2 * n), word(2, 2 * n + 1)))
        .collect();
    let (a, w, copy) = ("/books/a.txt", "/books/w.txt", "/books/n.txt");
    let books = vec![
        ("ספר א", "/א", a, 0, a_lines.join("\n")),
        ("ספר ב", "/ב", w, 1, w_lines.join("\n")),
    ];
    let library = build_library_of(&books, false);
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    // (book, line, semantic score), in the order of the results.
    let results = |engine: &SearchEngine, facets: &[&str]| -> Vec<(String, u64, Option<f32>)> {
        let response = search(engine, query, facets, SemanticRetrievalMode::SemanticOnly);
        assert!(
            response.fallback_reason.is_none(),
            "{:?}",
            response.fallback_reason
        );
        response
            .results
            .into_iter()
            .map(|hit| (hit.file_path, hit.segment, hit.semantic_score))
            .collect()
    };
    let of = |results: &[(String, u64, Option<f32>)], book: &str| -> Vec<(u64, Option<f32>)> {
        results
            .iter()
            .filter(|(of, _, _)| of == book)
            .map(|(_, line, score)| (*line, *score))
            .collect()
    };

    let before = results(&engine, &["/א"]);
    assert_eq!(of(&before, a).len(), 6, "{before:?}");
    // One line of the big book copied into a new book of the admitted category.
    add_books(
        &mut engine,
        &[("ספר חדש", "/א", copy, 2, w_lines[0].clone())],
    );
    let after = results(&engine, &["/א"]);
    assert_eq!(
        of(&after, a),
        of(&before, a),
        "the admitted book's hits are the same, in the same order, at the same scores"
    );
    let copied = of(&after, copy);
    assert_eq!(copied.len(), 1, "the copied line is found: {after:?}");
    assert!(
        after.iter().all(|(book, _, _)| book == a || book == copy),
        "no line of a book the filter does not admit: {after:?}"
    );
    // At the score its vector has: the one the big book's line, which the set records it
    // in, has under the big book's own filter.
    let in_w = engine
        .search_semantic(
            query.to_string(),
            vec!["/ב".to_string()],
            400,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::SemanticOnly,
            None,
            false,
            false,
            None,
            &SemanticCancellationToken::new(),
            None,
        )
        .unwrap();
    let source = in_w
        .results
        .iter()
        .find(|hit| hit.file_path == w && hit.segment == 0)
        .expect("the big book's line is found under its own filter");
    assert_eq!(copied[0].1, source.semantic_score);
}

/// A text copied into a book of another category, and still in its own, is found under
/// either filter, each in its own book. Unfiltered, the book the set records it in comes
/// first.
#[test]
fn a_text_copied_into_another_category_is_found_under_each_filter() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let copy = "/books/copy.txt";
    add_books(
        &mut engine,
        &[("עותק", "/עותקים", copy, 2, BERACHOT_TEXT.to_string())],
    );

    let copies = semantic_lines(&engine, BERACHOT_TEXT, &["/עותקים"]);
    assert_eq!(
        copies.first(),
        Some(&(copy.to_string(), BERACHOT_TEXT.to_string(), 0))
    );
    assert!(
        copies.iter().all(|(book, _, _)| book == copy),
        "the vector's records name berachot, which still holds the text, and which the \
         filter does not admit: no line of it comes back: {copies:?}"
    );
    assert_eq!(
        semantic_lines(&engine, BERACHOT_TEXT, &["/משנה/זרעים"]).first(),
        Some(&(BERACHOT.to_string(), BERACHOT_TEXT.to_string(), 0))
    );
    assert_eq!(
        semantic_lines(&engine, BERACHOT_TEXT, &[]).first(),
        Some(&(BERACHOT.to_string(), BERACHOT_TEXT.to_string(), 0))
    );
}

/// A text copied into a book of its own category is an arrival of that book whose vector the
/// scan reaches already, through the book the set records it in: it is not weighed again,
/// and both books' lines of it come back under the category's filter.
#[test]
fn a_text_copied_within_its_category_is_found_in_both_books() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let copy = "/books/copy.txt";
    add_books(
        &mut engine,
        &[("עותק", "/משנה/זרעים", copy, 2, BERACHOT_TEXT.to_string())],
    );
    let mut found: Vec<(String, u64)> = semantic_lines(&engine, BERACHOT_TEXT, &["/משנה/זרעים"])
        .into_iter()
        .filter(|(_, text, _)| text == BERACHOT_TEXT)
        .map(|(book, _, line)| (book, line))
        .collect();
    found.sort();
    assert_eq!(found, [(BERACHOT.to_string(), 0), (copy.to_string(), 0)]);
}

/// F2 of the second audit: a passage copied into a new book after opening. Unfiltered finds
/// every line its filter does; without the column, which has no arrivals, neither finds the
/// copy.
#[test]
fn a_text_copied_into_a_new_book_is_found_unfiltered_where_its_filter_finds_it() {
    for without_column in [false, true] {
        let library = build_library_of(&default_books(), without_column);
        let mut engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        let copy = "/books/copy.txt";
        add_books(
            &mut engine,
            &[(
                "עותק",
                "/עותקים",
                copy,
                2,
                format!("שורה פותחת בספר העותק ארוכה דיה לעמוד\n{BERACHOT_TEXT}"),
            )],
        );
        let lines = |facets: &[&str]| -> BTreeSet<(String, u64)> {
            semantic_lines(&engine, BERACHOT_TEXT, facets)
                .into_iter()
                .filter(|(_, text, _)| text == BERACHOT_TEXT)
                .map(|(book, _, line)| (book, line))
                .collect()
        };
        let context = format!("without column: {without_column}");
        let filtered = lines(&["/עותקים"]);
        let unfiltered = lines(&[]);
        assert!(
            filtered.is_subset(&unfiltered),
            "every line the filter finds is a line unfiltered: {filtered:?}, {unfiltered:?}, \
             {context}"
        );
        let original = (BERACHOT.to_string(), 0);
        let copied = (copy.to_string(), 1);
        if without_column {
            assert_eq!(filtered, BTreeSet::new(), "{context}");
            assert_eq!(unfiltered, BTreeSet::from([original]), "{context}");
        } else {
            assert_eq!(filtered, BTreeSet::from([copied.clone()]), "{context}");
            assert_eq!(unfiltered, BTreeSet::from([original, copied]), "{context}");
        }
    }
}

/// A set removed and installed again at its directory starts its generations over; plans
/// made with the set it replaced are not used for it.
#[test]
fn a_set_installed_again_at_its_directory_is_planned_afresh() {
    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let copy = "/books/copy.txt";
    let mut books = default_books();
    books.push((
        "עותק",
        "/עותקים",
        copy,
        5,
        format!("פתיחה לספר העותק ארוכה דיה\n{BERACHOT_TEXT}"),
    ));
    let old = build_library_of(&books, false);
    let other = build_library_of(&default_books(), false);
    let mut engine = old.engine();
    let lines = |engine: &SearchEngine, facets: &[&str]| -> BTreeSet<(String, u64)> {
        semantic_lines(engine, BERACHOT_TEXT, facets)
            .into_iter()
            .filter(|(_, text, _)| text == BERACHOT_TEXT)
            .map(|(book, _, line)| (book, line))
            .collect()
    };
    let both = BTreeSet::from([(BERACHOT.to_string(), 0), (copy.to_string(), 1)]);
    engine.open_semantic_artifact(old.input()).unwrap();
    assert_eq!(lines(&engine, &[]), both);

    // The set that does not record the copy, at the same directory and generation.
    engine.disable_semantic();
    std::fs::remove_dir_all(&old.vectors).unwrap();
    copy_dir(&other.vectors, &old.vectors);
    engine.open_semantic_artifact(old.input()).unwrap();
    let filtered = lines(&engine, &["/עותקים"]);
    let unfiltered = lines(&engine, &[]);
    assert_eq!(filtered, BTreeSet::from([(copy.to_string(), 1)]));
    assert_eq!(unfiltered, both, "the copy is an arrival of the new set's");
}

/// A text two admitted books hold, each many times over, and the set records in neither: more
/// lines of it than a hit resolves to. Which of them come back does not depend on how a map
/// of books happens to iterate, so it is the same after every commit, each of which plans
/// the filter afresh.
#[test]
fn the_lines_of_a_planned_search_are_the_same_whatever_the_plan_iterates() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let copies = |key: &'static str, order: u32| -> Book {
        (
            "עותקים",
            "/עותקים",
            key,
            order,
            vec![BERACHOT_TEXT; 20].join("\n"),
        )
    };
    add_books(
        &mut engine,
        &[
            copies("/books/copies-b.txt", 7),
            copies("/books/copies-a.txt", 8),
        ],
    );
    let lines = |engine: &SearchEngine| -> Vec<(String, u64)> {
        let response = engine
            .search_semantic(
                BERACHOT_TEXT.to_string(),
                vec!["/עותקים".to_string()],
                50,
                0,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::SemanticOnly,
                None,
                false,
                false,
                None,
                &SemanticCancellationToken::new(),
                None,
            )
            .unwrap();
        response
            .results
            .into_iter()
            .filter(|hit| hit.snippet_html == BERACHOT_TEXT)
            .map(|hit| (hit.file_path, hit.segment))
            .collect()
    };
    let first = lines(&engine);
    assert_eq!(first.len(), 32, "one hit's lines, at most: {first:?}");
    assert!(
        first
            .iter()
            .filter(|(book, _)| book == "/books/copies-a.txt")
            .count()
            == 20,
        "the admitted books in name order: {first:?}"
    );
    for round in 0..6u32 {
        engine
            .add_text_book(
                "ספר נוסף".to_string(),
                "/אחר".to_string(),
                format!("/books/another-{round}.txt"),
                format!("שורה נוספת ארוכה דיה לעמוד לבדה מספר {round}"),
                None,
                TextStorage::InIndex,
                None,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        assert_eq!(lines(&engine), first, "after commit {round}");
    }
}

/// A query with nothing to embed fails the semantic half of that one search: the lexical
/// half is served and the session goes on serving.
#[test]
fn a_query_with_nothing_to_embed_falls_back_for_that_query_only() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    let response = search(&engine, " ", &[], SemanticRetrievalMode::SemanticOnly);
    assert!(!response.semantic_available);
    assert!(
        response
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("nothing to embed")),
        "{:?}",
        response.fallback_reason
    );
    assert_eq!(response.fallback_kind, Some(SemanticErrorKind::QueryFailed));

    assert_eq!(engine.semantic_status().state, SemanticState::Ready);
    let next = search(
        &engine,
        PROBE_LINE,
        &[],
        SemanticRetrievalMode::SemanticOnly,
    );
    assert!(next.semantic_available);
    assert_eq!(next.fallback_kind, None);
}

/// The release as the application downloads it: its segment, its manifest, and the
/// manifest's digest as the release publishes it.
fn release(package: &Path) -> (PathBuf, String, String) {
    use sha2::Digest;
    let manifest = std::fs::read_to_string(package.join("release.json")).unwrap();
    let digest = format!("{:x}", sha2::Sha256::digest(manifest.as_bytes()));
    (package.join("segment.oxv"), manifest, digest)
}

impl Library {
    /// What installing `segment` and `manifest_json` into `vectors_dir` takes, for this
    /// model.
    fn install_input(
        &self,
        vectors_dir: &Path,
        segment: &Path,
        manifest_json: &str,
        published_manifest_sha256: Option<String>,
    ) -> SemanticVectorsInstallInput {
        SemanticVectorsInstallInput {
            vectors_dir: vectors_dir.to_string_lossy().into_owned(),
            segment_path: segment.to_string_lossy().into_owned(),
            manifest_json: manifest_json.to_string(),
            published_manifest_sha256,
            model_identity_json: self.model_json(),
            update_from_identity_digest: None,
        }
    }
}

fn dir_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A release installs through the API as the build binary installs it, and reports itself,
/// opens, serves and verifies.
#[test]
fn a_release_installs_through_the_api_and_reports_itself() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let vectors = library.package.with_file_name("fresh");
    let absent = engine.semantic_vectors_info(dir_string(&vectors)).unwrap();
    assert!(!absent.present, "nothing installed is not an error");
    assert!(absent.model_family_id.is_empty());

    let (segment, manifest, digest) = release(&library.package);
    let input = || library.install_input(&vectors, &segment, &manifest, Some(digest.clone()));
    let report = engine.install_semantic_vectors(input(), &token).unwrap();
    assert_eq!(report.kind, SemanticVectorsPackageKind::Base);
    assert_eq!(report.library_version, LIBRARY_VERSION);
    assert_eq!(report.segments, 1);
    assert_eq!(report.slots_added, u64::from(EMBEDDED));
    assert!(!report.already_applied && !report.needs_compaction);
    assert!(segment.exists(), "a segment outside incoming/ is copied");

    let info = engine.semantic_vectors_info(dir_string(&vectors)).unwrap();
    assert!(info.present && !info.recovered_from_previous);
    assert_eq!(info.generation, report.generation);
    assert_eq!(
        (info.library_version, info.library_release_tag.as_str()),
        (LIBRARY_VERSION, RELEASE_TAG)
    );
    assert_eq!(info.identity_digest.len(), 64);
    assert_eq!(info.model_family_id, library.model.family_id);
    assert_eq!(info.slots_live, u64::from(EMBEDDED));
    assert_eq!(info.bytes_on_disk, report.bytes_on_disk);
    assert_eq!(info.segments.len(), 1);
    assert_eq!(info.segments[0].kind, SemanticVectorsPackageKind::Base);
    assert_eq!(info.segments[0].to_library_version, LIBRARY_VERSION);

    // A base replaces whatever the set holds, itself included.
    let again = engine.install_semantic_vectors(input(), &token).unwrap();
    assert!(!again.already_applied);
    assert!(again.generation > report.generation);
    assert_eq!(again.segments, 1);

    let verified = engine
        .verify_semantic_vectors(dir_string(&vectors), &token)
        .unwrap();
    assert_eq!(
        (verified.generation, verified.segments),
        (again.generation, 1)
    );
    assert!(verified.bytes_checked > 0);

    engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir_string(&vectors),
            ..library.input()
        })
        .unwrap();
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &[]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 3))
    );
}

/// Replacing the model through the public install API collects the incompatible backup,
/// while an update of the same model keeps its usable rollback generation.
#[test]
fn a_new_model_release_discards_the_old_models_backup() {
    let mut library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, digest) = release(&library.package);
    engine
        .install_semantic_vectors(
            library.install_input(&library.vectors, &segment, &manifest, Some(digest)),
            &token,
        )
        .unwrap();
    assert!(
        library.vectors.join("PREVIOUS").is_file(),
        "an update of the same model keeps its usable rollback"
    );
    let old = engine
        .semantic_vectors_info(dir_string(&library.vectors))
        .unwrap();
    let old_segments: Vec<_> = old
        .segments
        .iter()
        .map(|segment| {
            library
                .vectors
                .join("segments")
                .join(format!("{}.oxv", segment.id))
        })
        .collect();
    assert!(old_segments.iter().all(|segment| segment.is_file()));

    library.model.family_id = "test-mock@new-model".to_string();
    std::fs::write(library.work.join("model.json"), library.model_json()).unwrap();
    let package = library.package.with_file_name("new-model-package");
    build_package(
        &library.index,
        &library.work,
        &library.model_file,
        LIBRARY_VERSION,
        RELEASE_TAG,
        &package,
        None,
    );
    let (segment, manifest, digest) = release(&package);
    let installed = engine
        .install_semantic_vectors(
            library.install_input(&library.vectors, &segment, &manifest, Some(digest)),
            &token,
        )
        .unwrap();
    assert!(installed.generation > old.generation);
    assert!(
        !library.vectors.join("PREVIOUS").exists(),
        "a different model cannot use the previous model's rollback"
    );
    assert!(
        old_segments.iter().all(|segment| !segment.exists()),
        "the incompatible model's vectors no longer occupy disk space"
    );
    let info = engine
        .semantic_vectors_info(dir_string(&library.vectors))
        .unwrap();
    assert_eq!(info.model_family_id, library.model.family_id);
    assert!(!info.recovered_from_previous);
    engine.open_semantic_artifact(library.input()).unwrap();
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &[]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 3))
    );
}

/// A release manifest's `requires` is information, and nothing reads it: the published v30
/// release says `indexSchemaVersion: 5` — the schema whose `chunkKey` column it is resolved
/// through — and a device whose index has no column this build uses installs, opens and
/// searches it all the same, resolving from the text.
#[test]
fn a_release_that_requires_schema_5_serves_an_index_without_the_column() {
    use sha2::Digest;
    let library = build_library_of(&default_books(), true);
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, _) = release(&library.package);
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    manifest["requires"] = serde_json::json!({
        "indexSchemaVersion": 5,
        "lineTextVersion": 1,
        "keyVersion": 1,
    });
    let manifest = serde_json::to_string_pretty(&manifest).unwrap();
    let digest = format!("{:x}", sha2::Sha256::digest(manifest.as_bytes()));
    let vectors = library.package.with_file_name("requires-5");
    engine
        .install_semantic_vectors(
            library.install_input(&vectors, &segment, &manifest, Some(digest)),
            &token,
        )
        .expect("an index without the column installs a release that requires version 5");
    let status = engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir_string(&vectors),
            ..library.input()
        })
        .expect("and opens it");
    assert!(status.available, "{:?}", status.last_error);
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &[]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 3)),
        "and serves it"
    );
    let metadata: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(library.index.join("otzaria_index_meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["schema_version"], 12);
    assert!(
        metadata.get("chunk_key_version").is_none(),
        "the index stayed without a recipe for its column"
    );
}

/// A segment published compressed is expanded and installed, and nothing of it is left
/// behind, installed or refused.
#[test]
fn a_compressed_release_is_expanded_and_installed() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, digest) = release(&library.package);
    let compressed = segment.with_extension("oxv.zst");
    let bytes = zstd::stream::encode_all(std::fs::File::open(&segment).unwrap(), 3).unwrap();
    std::fs::write(&compressed, &bytes).unwrap();
    let truncated = segment.with_extension("truncated.oxv.zst");
    std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
    let incoming = |vectors: &Path| {
        std::fs::read_dir(vectors.join("incoming"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    };

    let vectors = library.package.with_file_name("from-zst");
    let error = match engine.install_semantic_vectors(
        library.install_input(&vectors, &truncated, &manifest, Some(digest.clone())),
        &token,
    ) {
        Ok(_) => panic!("a truncated segment must be refused"),
        Err(error) => error,
    };
    assert_eq!(
        error.kind,
        SemanticErrorKind::ArtifactCorrupt,
        "{}",
        error.message
    );
    assert_eq!(incoming(&vectors), 0);
    assert!(
        !engine
            .semantic_vectors_info(dir_string(&vectors))
            .unwrap()
            .present
    );

    let report = engine
        .install_semantic_vectors(
            library.install_input(&vectors, &compressed, &manifest, Some(digest)),
            &token,
        )
        .unwrap();
    assert_eq!(report.slots_added, u64::from(EMBEDDED));
    assert_eq!(incoming(&vectors), 0);
    assert!(compressed.exists(), "the download is the application's");
    engine
        .verify_semantic_vectors(dir_string(&vectors), &token)
        .unwrap();
}

/// Expansions in progress in the set at `vectors`: `(name, bytes)`.
fn expansions(vectors: &Path) -> Vec<(String, u64)> {
    std::fs::read_dir(vectors.join("incoming"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        entry.metadata().map_or(0, |meta| meta.len()),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A compressed "segment" that expands to 4 GiB of zeros, from 4,096 copies of one frame,
/// so an install of it is still expanding whenever a test looks.
fn endless_download(path: &Path) {
    let frame = zstd::stream::encode_all(&vec![0u8; 1 << 20][..], 1).unwrap();
    std::fs::write(path, frame.repeat(4096)).unwrap();
}

fn assert_busy(result: Result<impl Sized, SemanticError>, doing: &str) {
    match result {
        Ok(_) => panic!("{doing} must be refused while another runs"),
        Err(error) => {
            // A busy set is no session conflict: what an application does about one —
            // `disableSemantic` — would drop a session that is serving, for an install that
            // only has to wait.
            assert_eq!(
                (error.kind, error.field.as_deref()),
                (SemanticErrorKind::VectorsBusy, Some("vectors_dir")),
                "{doing}: {}",
                error.message
            );
        }
    }
}

/// One install or compaction of a set at a time. While an install is expanding a
/// compressed download, a second install of the same set — a valid release — and a
/// compaction are refused at once as busy, without reading or writing anything; an
/// install into another set is not held up. The first, cancelled, leaves nothing in
/// `incoming/` and the set as it was, and the valid release then installs.
#[test]
fn a_second_install_of_a_set_while_one_expands_is_refused_and_changes_nothing() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let library = build_library();
    let downloads = library.work.join("downloads");
    std::fs::create_dir_all(downloads.join("a")).unwrap();
    std::fs::create_dir_all(downloads.join("b")).unwrap();
    let endless = downloads.join("a/segment.oxv.zst");
    endless_download(&endless);
    let (segment, manifest, digest) = release(&library.package);
    // The same file name as the other download, in another folder.
    let valid = downloads.join("b/segment.oxv.zst");
    std::fs::write(
        &valid,
        zstd::stream::encode_all(std::fs::File::open(&segment).unwrap(), 1).unwrap(),
    )
    .unwrap();
    let engine = Arc::new(library.engine());
    let vectors = library.vectors.clone();
    let before = engine.semantic_vectors_info(dir_string(&vectors)).unwrap();

    let token = Arc::new(SemanticCancellationToken::new());
    let first = {
        let engine = Arc::clone(&engine);
        let token = Arc::clone(&token);
        let input = library.install_input(&vectors, &endless, &manifest, Some(digest.clone()));
        std::thread::spawn(move || engine.install_semantic_vectors(input, &token))
    };
    let started = Instant::now();
    while !expansions(&vectors)
        .iter()
        .any(|(name, bytes)| name.starts_with(".expanding-") && *bytes > 1 << 20)
    {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the first install never started expanding"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    let fresh = SemanticCancellationToken::new();
    assert_busy(
        engine.install_semantic_vectors(
            library.install_input(&vectors, &valid, &manifest, Some(digest.clone())),
            &fresh,
        ),
        "a second install",
    );
    assert_busy(
        engine.compact_semantic_vectors(
            dir_string(&vectors),
            None,
            Some(SemanticCompactionPolicy {
                force: true,
                ..SemanticCompactionPolicy::defaults()
            }),
            &fresh,
        ),
        "a compaction",
    );
    // Another set is another set.
    let elsewhere = library.package.with_file_name("elsewhere");
    engine
        .install_semantic_vectors(
            library.install_input(&elsewhere, &valid, &manifest, Some(digest.clone())),
            &fresh,
        )
        .unwrap();
    // The first install's expansion, its segment and its lock file, and nothing else.
    let mut written: Vec<String> = expansions(&vectors)
        .into_iter()
        .map(|(name, _)| {
            name.rsplit_once('.')
                .map_or(name.clone(), |(_, suffix)| suffix.to_string())
        })
        .collect();
    written.sort();
    assert_eq!(
        written,
        ["lock", "oxv"],
        "the refused install wrote nothing: {:?}",
        expansions(&vectors)
    );

    token.cancel();
    let error = match first.join().unwrap() {
        Ok(_) => panic!("4 GiB of zeros is no segment"),
        Err(error) => error,
    };
    assert_eq!(
        error.kind,
        SemanticErrorKind::Cancelled,
        "{}",
        error.message
    );
    assert_eq!(expansions(&vectors), Vec::new(), "nothing is left behind");
    let after = engine.semantic_vectors_info(dir_string(&vectors)).unwrap();
    assert_eq!(
        (after.generation, after.bytes_on_disk),
        (before.generation, before.bytes_on_disk)
    );

    let report = engine
        .install_semantic_vectors(
            library.install_input(&vectors, &valid, &manifest, Some(digest)),
            &fresh,
        )
        .unwrap();
    assert!(report.generation > before.generation);
    assert_eq!(expansions(&vectors), Vec::new());
    engine
        .verify_semantic_vectors(dir_string(&vectors), &fresh)
        .unwrap();
}

/// In the other order — the valid release first, a download that is not it second — the
/// second is refused for what it is and leaves the set as the first made it, and nothing of
/// either expansion stays behind.
#[test]
fn a_refused_install_after_a_valid_one_leaves_the_set_as_it_made_it() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, digest) = release(&library.package);
    let valid = library.work.join("segment.oxv.zst");
    std::fs::write(
        &valid,
        zstd::stream::encode_all(std::fs::File::open(&segment).unwrap(), 1).unwrap(),
    )
    .unwrap();
    let zeros = library.work.join("zeros.oxv.zst");
    std::fs::write(
        &zeros,
        zstd::stream::encode_all(&vec![0u8; 1 << 20][..], 1).unwrap(),
    )
    .unwrap();
    let vectors = &library.vectors;

    let installed = engine
        .install_semantic_vectors(
            library.install_input(vectors, &valid, &manifest, Some(digest.clone())),
            &token,
        )
        .unwrap();
    let error = match engine.install_semantic_vectors(
        library.install_input(vectors, &zeros, &manifest, Some(digest)),
        &token,
    ) {
        Ok(_) => panic!("zeros are no segment"),
        Err(error) => error,
    };
    assert_eq!(
        error.kind,
        SemanticErrorKind::ArtifactCorrupt,
        "{}",
        error.message
    );
    let info = engine.semantic_vectors_info(dir_string(vectors)).unwrap();
    assert_eq!(info.generation, installed.generation);
    assert_eq!(expansions(vectors), Vec::new());
    engine
        .verify_semantic_vectors(dir_string(vectors), &token)
        .unwrap();
}

/// An install or a compaction in another process holds the sidecar's lock on the set, and
/// meets this one there: refused as busy too, by the kind of the sidecar's refusal.
#[test]
fn an_install_or_compaction_under_another_process_lock_is_refused_as_busy() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, digest) = release(&library.package);
    // What another process's install holds while it runs.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(library.vectors.join(".lock"))
        .unwrap();
    lock.try_lock().unwrap();

    assert_busy(
        engine.install_semantic_vectors(
            library.install_input(&library.vectors, &segment, &manifest, Some(digest.clone())),
            &token,
        ),
        "an install",
    );
    assert_busy(
        engine.compact_semantic_vectors(
            dir_string(&library.vectors),
            None,
            Some(SemanticCompactionPolicy {
                force: true,
                ..SemanticCompactionPolicy::defaults()
            }),
            &token,
        ),
        "a compaction",
    );
    assert_busy(
        engine.retire_previous_semantic_generation(dir_string(&library.vectors)),
        "a retirement of the previous generation",
    );

    drop(lock);
    engine
        .install_semantic_vectors(
            library.install_input(&library.vectors, &segment, &manifest, Some(digest)),
            &token,
        )
        .unwrap();
}

/// The set's lock held a moment after an install returned — as a process spawned during the
/// install holds it until it execs — is waited out, by an install and by a compaction; a
/// cancel ends the wait.
#[test]
fn an_install_or_compaction_waits_out_a_lock_held_a_moment() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, digest) = release(&library.package);
    let install = |token: &SemanticCancellationToken| {
        engine.install_semantic_vectors(
            library.install_input(&library.vectors, &segment, &manifest, Some(digest.clone())),
            token,
        )
    };
    let hold = || {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(library.vectors.join(".lock"))
            .unwrap();
        lock.try_lock().unwrap();
        lock
    };
    let held_for_a_moment = || {
        let lock = hold();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(lock);
        })
    };

    let holder = held_for_a_moment();
    let installed = install(&token).expect("an install waits for the lock");
    holder.join().unwrap();

    let holder = held_for_a_moment();
    engine
        .compact_semantic_vectors(
            dir_string(&library.vectors),
            None,
            Some(SemanticCompactionPolicy {
                force: true,
                ..SemanticCompactionPolicy::defaults()
            }),
            &token,
        )
        .expect("a compaction waits for the lock");
    holder.join().unwrap();
    let info = engine
        .semantic_vectors_info(dir_string(&library.vectors))
        .unwrap();
    assert!(info.generation > installed.generation);

    let lock = hold();
    let cancelled = SemanticCancellationToken::new();
    cancelled.cancel();
    let Err(error) = install(&cancelled) else {
        panic!("a cancelled install must not install");
    };
    assert_eq!(
        error.kind,
        SemanticErrorKind::Cancelled,
        "{}",
        error.message
    );
    drop(lock);
}

/// An expansion is its install's until the install returns, though its file is written and
/// closed before the sidecar takes it: its lock file stays locked all along, so an install
/// in another process does not take the file for abandoned in between. One whose process is
/// gone — its lock file unlocked — is removed, lock file and all; an expansion file with no
/// lock file only once it is old. The application's own files are left alone.
#[test]
fn an_expansion_waiting_for_its_install_is_not_taken_for_abandoned() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, digest) = release(&library.package);
    let compressed = library.work.join("segment.oxv.zst");
    std::fs::write(
        &compressed,
        zstd::stream::encode_all(std::fs::File::open(&segment).unwrap(), 1).unwrap(),
    )
    .unwrap();
    let incoming = library.vectors.join("incoming");
    std::fs::create_dir_all(&incoming).unwrap();
    for name in [
        // Written and closed, its install in another process not yet returned.
        ".expanding-waiting.lock",
        ".expanding-waiting.oxv",
        // Its process gone.
        ".expanding-gone.lock",
        ".expanding-gone.oxv",
        // No lock file: one a moment old, one an hour and more.
        ".expanding-stray.oxv",
        ".expanding-old.oxv",
        "download.part",
    ] {
        std::fs::write(incoming.join(name), b"half").unwrap();
    }
    let waiting = std::fs::OpenOptions::new()
        .write(true)
        .open(incoming.join(".expanding-waiting.lock"))
        .unwrap();
    waiting.try_lock().unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(incoming.join(".expanding-old.oxv"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7_200))
        .unwrap();

    let install = || {
        engine
            .install_semantic_vectors(
                library.install_input(
                    &library.vectors,
                    &compressed,
                    &manifest,
                    Some(digest.clone()),
                ),
                &token,
            )
            .unwrap()
    };
    let left = || {
        let mut left: Vec<String> = expansions(&library.vectors)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        left.sort();
        left
    };
    install();
    assert_eq!(
        left(),
        [
            ".expanding-stray.oxv",
            ".expanding-waiting.lock",
            ".expanding-waiting.oxv",
            "download.part"
        ]
    );

    // A concurrent build-binary spawn can inherit the open file description
    // between fork and exec, even with CLOEXEC. Keep such a duplicate here so
    // the unlocked-fixture transition cannot depend on child scheduling.
    #[cfg(unix)]
    let inherited = waiting.try_clone().unwrap();
    waiting.unlock().unwrap();
    drop(waiting);
    install();
    assert_eq!(left(), [".expanding-stray.oxv", "download.part"]);
    #[cfg(unix)]
    drop(inherited);
}

/// Planning a filtered search opens the set beside the session without its lock, and
/// cleans nothing: a garbage generation the first filtered search finds stays where it is,
/// and installs that run beside filtered searches — each of which plans afresh against the
/// generation the last install made — are never refused as busy.
#[test]
fn a_filtered_search_opens_the_set_without_its_lock_and_cleans_nothing() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let garbage = library.vectors.join("gen-000999");
    std::fs::create_dir_all(&garbage).unwrap();
    assert!(semantic_lines(&engine, PROBE_LINE, &["/מקרא/תורה"])
        .iter()
        .any(|(book, _, _)| book == GENESIS));
    assert!(
        garbage.exists(),
        "the first filtered search of a generation cleans nothing"
    );

    // Two releases of the index, alternated, so that each install is a new generation.
    let releases: Vec<(PathBuf, String, String)> =
        [(31u32, "v31-20261002000000"), (32, "v32-20261003000000")]
            .into_iter()
            .map(|(version, tag)| {
                let out = library.work.join(format!("package-{version}"));
                build_package(
                    &library.index,
                    &library.work,
                    &library.model_file,
                    version,
                    tag,
                    &out,
                    None,
                );
                release(&out)
            })
            .collect();
    let searching = std::sync::atomic::AtomicBool::new(true);
    let (outcomes, searches) = std::thread::scope(|scope| {
        let searcher = scope.spawn(|| {
            let mut searches = 0u32;
            while searching.load(std::sync::atomic::Ordering::Acquire) {
                search(
                    &engine,
                    PROBE_LINE,
                    &["/מקרא/תורה"],
                    SemanticRetrievalMode::SemanticOnly,
                );
                searches += 1;
            }
            searches
        });
        let outcomes: Vec<Result<(), (SemanticErrorKind, String)>> = (0..8)
            .map(|round| {
                let (segment, manifest, digest) = &releases[round % 2];
                engine
                    .install_semantic_vectors(
                        library.install_input(
                            &library.vectors,
                            segment,
                            manifest,
                            Some(digest.clone()),
                        ),
                        &SemanticCancellationToken::new(),
                    )
                    .map(drop)
                    .map_err(|error| (error.kind, error.message))
            })
            .collect();
        searching.store(false, std::sync::atomic::Ordering::Release);
        (outcomes, searcher.join().unwrap())
    });
    let refused: Vec<&(SemanticErrorKind, String)> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .collect();
    assert!(
        refused.is_empty(),
        "every install went through: {refused:?}"
    );
    assert!(searches > 0);
}

/// A release that is not the one published, or not for this installation, is refused by
/// kind and field, and the set is left as it was.
#[test]
fn a_release_not_published_or_not_for_this_installation_is_refused() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let (segment, manifest, digest) = release(&library.package);
    let before = engine
        .semantic_vectors_info(dir_string(&library.vectors))
        .unwrap();
    let refusal =
        |input: SemanticVectorsInstallInput| match engine.install_semantic_vectors(input, &token) {
            Ok(_) => panic!("the release must be refused"),
            Err(error) => error,
        };

    let error = refusal(library.install_input(
        &library.vectors,
        &segment,
        &manifest,
        Some(digest.replace(&digest[..2], "00")),
    ));
    assert_eq!(
        error.kind,
        SemanticErrorKind::ArtifactNotPublished,
        "{}",
        error.message
    );

    let error = refusal(library.install_input(
        &library.vectors,
        &segment,
        "{\"not\": \"a release\"}",
        None,
    ));
    assert_eq!(
        (error.kind, error.field.as_deref()),
        (SemanticErrorKind::ArtifactCorrupt, Some("manifest_json")),
        "{}",
        error.message
    );
    let error = refusal(library.install_input(
        &library.vectors,
        &library.package.join("absent.oxv"),
        &manifest,
        None,
    ));
    assert_eq!(
        (error.kind, error.field.as_deref()),
        (SemanticErrorKind::InvalidInput, Some("segment_path")),
        "{}",
        error.message
    );

    let edits: [IdentityEdit; 2] = [
        ("model.chunking_identity", |model| {
            model.chunking_identity ^= 1
        }),
        ("model.family_id", |model| {
            model.family_id.push_str("-other")
        }),
    ];
    for (field, edit) in edits {
        let mut model = library.model.clone();
        edit(&mut model);
        let error = refusal(SemanticVectorsInstallInput {
            model_identity_json: serde_json::to_string(&model).unwrap(),
            ..library.install_input(&library.vectors, &segment, &manifest, Some(digest.clone()))
        });
        assert_eq!(
            error.kind,
            SemanticErrorKind::ArtifactIncompatible,
            "{}",
            error.message
        );
        assert_eq!(error.field.as_deref(), Some(field), "{}", error.message);
    }

    let after = engine
        .semantic_vectors_info(dir_string(&library.vectors))
        .unwrap();
    assert_eq!(
        (after.generation, after.bytes_on_disk),
        (before.generation, before.bytes_on_disk)
    );
}

/// The next release, installed under an open session, is what that session serves.
#[test]
fn an_install_moves_the_open_session_onto_the_release() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    assert_eq!(
        engine.semantic_status().vectors_library_version,
        Some(LIBRARY_VERSION)
    );

    replace_book(
        &mut engine,
        (
            "בראשית",
            "/מקרא/תורה",
            GENESIS,
            0,
            format!("שורה חדשה בראש הספר לפני כל השאר\n{GENESIS_TEXT}"),
        ),
    );
    let next = library.package.with_file_name("package-next");
    build_package(
        &library.index,
        &library.work,
        &library.model_file,
        LIBRARY_VERSION + 1,
        "v31-20261101000000",
        &next,
        None,
    );
    let (segment, manifest, digest) = release(&next);
    let report = engine
        .install_semantic_vectors(
            library.install_input(&library.vectors, &segment, &manifest, Some(digest)),
            &SemanticCancellationToken::new(),
        )
        .unwrap();
    assert_eq!(report.library_version, LIBRARY_VERSION + 1);

    let status = engine.semantic_status();
    assert_eq!(status.state, SemanticState::Ready);
    assert_eq!(status.vectors_library_version, Some(LIBRARY_VERSION + 1));
    assert_eq!(status.vector_count, EMBEDDED + 1);
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &[]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 4))
    );
}

/// A set compacts when its policy asks, or when forced; the open session follows it, and
/// records move onto the lines that hold their text when the index has the column and is
/// of the set's library version.
#[test]
fn a_set_compacts_when_asked_and_the_session_follows() {
    for without_column in [false, true] {
        let library = build_library_of(&default_books(), without_column);
        let mut engine = library.engine();
        let token = SemanticCancellationToken::new();
        let vectors = dir_string(&library.vectors);
        engine.open_semantic_artifact(library.input()).unwrap();

        let unforced = engine
            .compact_semantic_vectors(vectors.clone(), None, None, &token)
            .unwrap();
        assert!(!unforced.compacted, "one base wants no compaction");

        replace_book(
            &mut engine,
            (
                "בראשית",
                "/מקרא/תורה",
                GENESIS,
                0,
                format!("ויהי ערב ויהי בקר יום אחד ושני ושלישי\n{GENESIS_TEXT}"),
            ),
        );
        let forced = SemanticCompactionPolicy {
            force: true,
            ..SemanticCompactionPolicy::defaults()
        };
        let report = engine
            .compact_semantic_vectors(
                vectors.clone(),
                Some(LIBRARY_VERSION),
                Some(forced.clone()),
                &token,
            )
            .unwrap();
        assert!(report.compacted, "{}", report.reason);
        assert!(report.generation > unforced.generation);
        assert_eq!(report.slots_after, u64::from(EMBEDDED));
        if without_column {
            assert_eq!(
                (report.hints_refreshed, report.records_pruned),
                (0, 0),
                "without the column, records are kept as they are"
            );
        } else {
            assert!(report.hints_refreshed >= 1, "{}", report.reason);
        }

        let info = engine.semantic_vectors_info(vectors.clone()).unwrap();
        assert_eq!(info.generation, report.generation);
        assert_eq!(info.segments.len(), 1);
        assert_eq!(info.segments[0].kind, SemanticVectorsPackageKind::Compacted);
        let status = engine.semantic_status();
        assert_eq!(status.state, SemanticState::Ready);
        assert!(!status.needs_compaction);
        assert_eq!(
            semantic_lines(&engine, PROBE_LINE, &[]).first(),
            Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 4)),
            "without column: {without_column}"
        );

        // Another library version's index re-anchors nothing.
        let other = engine
            .compact_semantic_vectors(
                vectors.clone(),
                Some(LIBRARY_VERSION + 1),
                Some(forced),
                &token,
            )
            .unwrap();
        assert_eq!((other.hints_refreshed, other.records_pruned), (0, 0));
    }
}

/// A policy out of range is refused before anything is read, by the option at fault.
#[test]
fn a_compaction_policy_out_of_range_is_invalid_input() {
    let library = build_library();
    let engine = library.engine();
    let policies = [
        (
            "policy.min_free_space_factor",
            SemanticCompactionPolicy {
                min_free_space_factor: 0.5,
                ..SemanticCompactionPolicy::defaults()
            },
        ),
        (
            "policy.max_delta_ratio",
            SemanticCompactionPolicy {
                max_delta_ratio: f64::NAN,
                ..SemanticCompactionPolicy::defaults()
            },
        ),
        (
            "policy.max_dead_ratio",
            SemanticCompactionPolicy {
                max_dead_ratio: -0.1,
                ..SemanticCompactionPolicy::defaults()
            },
        ),
    ];
    for (field, policy) in policies {
        let error = match engine.compact_semantic_vectors(
            dir_string(&library.vectors),
            None,
            Some(policy),
            &SemanticCancellationToken::new(),
        ) {
            Ok(report) => panic!("{field} must be refused: {}", report.reason),
            Err(error) => error,
        };
        assert_eq!(
            error.kind,
            SemanticErrorKind::InvalidInput,
            "{}",
            error.message
        );
        assert_eq!(error.field.as_deref(), Some(field));
    }
}

/// A damaged block, which opening does not read, is what verifying finds; after it, opening
/// refuses the segment too.
#[test]
fn verifying_finds_a_damaged_block_and_opening_refuses_it_after() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    for entry in std::fs::read_dir(library.vectors.join("segments")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "oxv") {
            let mut bytes = std::fs::read(&path).unwrap();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
            std::fs::write(&path, bytes).unwrap();
        }
    }

    let error = match engine.verify_semantic_vectors(dir_string(&library.vectors), &token) {
        Ok(report) => panic!("the damage must be found: {} bytes", report.bytes_checked),
        Err(error) => error,
    };
    assert_eq!(
        error.kind,
        SemanticErrorKind::ArtifactCorrupt,
        "{}",
        error.message
    );
    let error = open_refusal(&engine, library.input());
    assert_refused(&engine, &error, SemanticErrorKind::ArtifactCorrupt, None);

    let missing = engine
        .verify_semantic_vectors(dir_string(&library.vectors.join("absent")), &token)
        .err()
        .expect("nothing to verify");
    assert_eq!(
        missing.kind,
        SemanticErrorKind::ArtifactMissing,
        "{}",
        missing.message
    );
}

/// Coverage counts the live lines the recipe embeds and those the set holds, the same from
/// the column and recomputed without it.
#[test]
fn coverage_counts_the_live_lines_the_set_holds() {
    for without_column in [false, true] {
        let library = build_library_of(&default_books(), without_column);
        let mut engine = library.engine();
        let token = SemanticCancellationToken::new();
        let vectors = dir_string(&library.vectors);
        let coverage = engine.semantic_coverage(vectors.clone(), &token).unwrap();
        assert_eq!(
            (
                coverage.live_keyed_lines,
                coverage.covered_lines,
                coverage.books_live,
                coverage.books_covered,
                coverage.vectors_library_version,
            ),
            (
                u64::from(EMBEDDED),
                u64::from(EMBEDDED),
                2,
                2,
                LIBRARY_VERSION
            ),
            "without column: {without_column}"
        );
        assert_eq!(coverage.ratio, 1.0);

        add_books(
            &mut engine,
            &[(
                "ספר נוסף",
                "/אחר",
                "/books/another.txt",
                2,
                "שורה שלא הייתה בספרייה כשהווקטורים נבנו ממנה".to_string(),
            )],
        );
        let coverage = engine.semantic_coverage(vectors.clone(), &token).unwrap();
        assert_eq!(
            (
                coverage.live_keyed_lines,
                coverage.covered_lines,
                coverage.books_live,
                coverage.books_covered,
            ),
            (u64::from(EMBEDDED) + 1, u64::from(EMBEDDED), 3, 2),
            "without column: {without_column}"
        );

        let cancelled = SemanticCancellationToken::new();
        cancelled.cancel();
        let error = engine
            .semantic_coverage(vectors.clone(), &cancelled)
            .err()
            .expect("a cancelled count");
        assert_eq!(error.kind, SemanticErrorKind::Cancelled);
    }
    let library = build_library();
    let missing = library
        .engine()
        .semantic_coverage(
            dir_string(&library.vectors.join("absent")),
            &SemanticCancellationToken::new(),
        )
        .err()
        .expect("nothing installed");
    assert_eq!(
        (missing.kind, missing.field.as_deref()),
        (SemanticErrorKind::ArtifactMissing, Some("vectors_dir"))
    );
}

/// The covered books are those with a line whose text the set holds, a copy of a covered
/// book among them, the same from the column and recomputed without it.
#[test]
fn covered_books_are_the_books_with_a_line_the_set_holds() {
    const ANOTHER: &str = "/books/another.txt";
    const COPY: &str = "/books/genesis-copy.txt";
    for without_column in [false, true] {
        let library = build_library_of(&default_books(), without_column);
        let mut engine = library.engine();
        let token = SemanticCancellationToken::new();
        let vectors = dir_string(&library.vectors);
        add_books(
            &mut engine,
            &[
                (
                    "ספר נוסף",
                    "/אחר",
                    ANOTHER,
                    2,
                    "שורה שלא הייתה בספרייה כשהווקטורים נבנו ממנה".to_string(),
                ),
                ("העתק בראשית", "/אישי", COPY, 3, GENESIS_TEXT.to_string()),
            ],
        );
        let covered = engine
            .semantic_covered_books(vectors.clone(), &token)
            .unwrap();
        assert_eq!(
            covered.file_paths,
            [BERACHOT, COPY, GENESIS].map(str::to_string),
            "without column: {without_column}"
        );
        let info = engine.semantic_vectors_info(vectors.clone()).unwrap();
        assert_eq!(
            (covered.generation, covered.vectors_library_version),
            (info.generation, LIBRARY_VERSION),
            "without column: {without_column}"
        );
        let coverage = engine.semantic_coverage(vectors.clone(), &token).unwrap();
        assert_eq!(
            (coverage.books_live, coverage.books_covered),
            (4, 3),
            "without column: {without_column}"
        );
        let again = engine
            .semantic_covered_books(vectors.clone(), &token)
            .unwrap();
        assert_eq!(
            (again.file_paths, again.set_key),
            (covered.file_paths, covered.set_key)
        );

        let cancelled = SemanticCancellationToken::new();
        cancelled.cancel();
        let error = engine
            .semantic_covered_books(vectors, &cancelled)
            .err()
            .expect("a cancelled listing");
        assert_eq!(error.kind, SemanticErrorKind::Cancelled);
    }
    let library = build_library();
    let missing = library
        .engine()
        .semantic_covered_books(
            dir_string(&library.vectors.join("absent")),
            &SemanticCancellationToken::new(),
        )
        .err()
        .expect("nothing installed");
    assert_eq!(
        (missing.kind, missing.field.as_deref()),
        (SemanticErrorKind::ArtifactMissing, Some("vectors_dir"))
    );
}

/// A set built from the index finds every record at its hint and covers every keyed line;
/// after a line is inserted above, the records below it are counted as moved.
#[test]
fn the_validator_finds_every_record_at_its_hint_until_lines_move() {
    use otzaria_semantic_search::semantic::segment_set::SegmentSet;
    use search_engine::semantic_plan::validate;
    let library = build_library();
    let fresh = validate(&library.index, &SegmentSet::open(&library.vectors).unwrap()).unwrap();
    let embedded = u64::from(EMBEDDED);
    assert_eq!(
        (
            fresh.keyed_lines,
            fresh.covered_lines,
            fresh.records,
            fresh.at_hint
        ),
        (embedded, embedded, embedded, embedded)
    );

    let mut engine = library.engine();
    replace_book(
        &mut engine,
        (
            "בראשית",
            "/מקרא/תורה",
            GENESIS,
            0,
            format!("שורה חדשה בראש הספר לפני כל השאר\n{GENESIS_TEXT}"),
        ),
    );
    drop(engine);
    let moved = validate(&library.index, &SegmentSet::open(&library.vectors).unwrap()).unwrap();
    assert_eq!(moved.records, embedded);
    assert_eq!(moved.keyed_lines, embedded + 1);
    assert!(moved.moved >= 1, "{moved:?}");
    assert_eq!(moved.at_hint + moved.moved + moved.gone, moved.records);
}

fn qa_window_copy_line() -> String {
    let letters: Vec<char> = "אבגדהוזחטיכלמנסעפצקרשת".chars().collect();
    (0..1000)
        .map(|n| {
            let mut value = n + 23;
            (0..6)
                .map(|_| {
                    let letter = letters[value % letters.len()];
                    value /= letters.len();
                    letter
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// An inner-window vector recorded only in A must be weighed and highlighted in B
/// after its parent line is copied there, both under B's filter and without a filter.
#[test]
fn qa_inner_windows_copied_to_another_book_are_found_filtered_and_unfiltered() {
    use otzaria_semantic_search::semantic::chunk_key::LineRef;
    use otzaria_semantic_search::semantic::chunker::Chunker;
    use otzaria_semantic_search::semantic::recipe::PASSAGE_PREFIX;
    let long = qa_window_copy_line();
    let windows = Chunker::new(production_chunking())
        .unwrap()
        .embedded_windows(
            &[LineRef {
                text: &long,
                section: 0,
            }],
            0,
        );
    let target = &windows[2];
    let query = target.text.strip_prefix(PASSAGE_PREFIX).unwrap();
    let library = build_library_of(
        &[("מקור", "/מקור", "/books/window-source.txt", 0, long.clone())],
        false,
    );
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    add_books(
        &mut engine,
        &[("העתק", "/העתק", "/books/window-copy.txt", 1, long)],
    );
    for facets in [&["/העתק"][..], &[][..]] {
        let response = search(&engine, query, facets, SemanticRetrievalMode::SemanticOnly);
        assert!(
            response.fallback_reason.is_none(),
            "{:?}",
            response.fallback_reason
        );
        let copied = response
            .results
            .iter()
            .find(|hit| hit.file_path == "/books/window-copy.txt")
            .unwrap_or_else(|| {
                panic!(
                    "the copy must resolve; returned {} results",
                    response.results.len()
                )
            });
        assert_eq!(
            copied.matched_window,
            target.ordinal,
            "copied source must use its inner-window vector: {:?}",
            response
                .results
                .iter()
                .map(|hit| (&hit.file_path, hit.matched_window, hit.semantic_score))
                .collect::<Vec<_>>()
        );
    }
}

/// B can already record the parent's anchor while gaining its inner windows later.
/// Discovery must compare the full window occurrences, rather than only new anchor keys.
#[test]
fn qa_inner_windows_arrive_under_an_anchor_already_recorded_in_the_target_book() {
    use otzaria_semantic_search::semantic::chunk_key::LineRef;
    use otzaria_semantic_search::semantic::chunker::Chunker;
    use otzaria_semantic_search::semantic::recipe::PASSAGE_PREFIX;
    let long = qa_window_copy_line();
    let windows = Chunker::new(production_chunking())
        .unwrap()
        .embedded_windows(
            &[LineRef {
                text: &long,
                section: 0,
            }],
            0,
        );
    let target = &windows[2];
    let query = target.text.strip_prefix(PASSAGE_PREFIX).unwrap();
    let first = windows[0]
        .text
        .strip_prefix(PASSAGE_PREFIX)
        .unwrap()
        .to_string();
    let library = build_library_of(
        &[
            ("מקור", "/מקור", "/books/window-source.txt", 0, long.clone()),
            ("העתק", "/העתק", "/books/window-copy.txt", 1, first),
        ],
        false,
    );
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    replace_book(
        &mut engine,
        ("העתק", "/העתק", "/books/window-copy.txt", 1, long),
    );
    for facets in [&["/העתק"][..], &[][..]] {
        let response = search(&engine, query, facets, SemanticRetrievalMode::SemanticOnly);
        assert!(
            response.fallback_reason.is_none(),
            "{:?}",
            response.fallback_reason
        );
        let copied = response
            .results
            .iter()
            .find(|hit| hit.file_path == "/books/window-copy.txt")
            .unwrap_or_else(|| {
                panic!(
                    "the copy must resolve; returned {} results",
                    response.results.len()
                )
            });
        assert_eq!(
            copied.matched_window,
            target.ordinal,
            "an existing anchor must not hide newly arrived inner windows: {:?}",
            response
                .results
                .iter()
                .map(|hit| (&hit.file_path, hit.matched_window, hit.semantic_score))
                .collect::<Vec<_>>()
        );
    }
}

/// A key already recorded in B can gain a second occurrence beneath another anchor.
/// Its new ordinal must survive changed-book discovery and per-key arrival deduplication.
#[test]
fn qa_shared_inner_window_copied_under_a_new_parent_within_the_same_book_is_found() {
    use otzaria_semantic_search::semantic::chunk_key::LineRef;
    use otzaria_semantic_search::semantic::chunker::Chunker;
    use otzaria_semantic_search::semantic::recipe::PASSAGE_PREFIX;
    let common = qa_window_copy_line();
    let original = format!("{}{common}", "אחד ".repeat(96));
    let additional = format!("{}{common}", "שני ".repeat(96));
    let chunker = Chunker::new(production_chunking()).unwrap();
    let windows = chunker.embedded_windows(
        &[LineRef {
            text: &original,
            section: 0,
        }],
        0,
    );
    let other_windows = chunker.embedded_windows(
        &[LineRef {
            text: &additional,
            section: 0,
        }],
        0,
    );
    assert_ne!(windows[0].text, other_windows[0].text);
    let target = &windows[2];
    assert_eq!(target.text, other_windows[2].text);
    let query = target.text.strip_prefix(PASSAGE_PREFIX).unwrap();
    let library = build_library_of(
        &[
            (
                "מקור",
                "/מקור",
                "/books/window-source.txt",
                0,
                original.clone(),
            ),
            (
                "העתק",
                "/העתק",
                "/books/window-copy.txt",
                1,
                original.clone(),
            ),
        ],
        false,
    );
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    replace_book(
        &mut engine,
        (
            "העתק",
            "/העתק",
            "/books/window-copy.txt",
            1,
            format!("{original}\n{additional}"),
        ),
    );
    let response = search(
        &engine,
        query,
        &["/העתק"],
        SemanticRetrievalMode::SemanticOnly,
    );
    assert!(
        response.fallback_reason.is_none(),
        "{:?}",
        response.fallback_reason
    );
    let copied: Vec<_> = response
        .results
        .iter()
        .filter(|hit| hit.file_path == "/books/window-copy.txt")
        .map(|hit| (hit.segment, hit.matched_window))
        .collect();
    assert_eq!(
        copied.len(),
        2,
        "both old and new parent must resolve: {copied:?}"
    );
    assert!(copied.contains(&(0, target.ordinal)));
    assert!(copied.contains(&(1, target.ordinal)));
}

#[test]
fn qa_published_book_hashes_match_the_live_index_source() {
    use otzaria_semantic_search::semantic::segment_set::SegmentSet;
    let library = build_library();
    let engine = library.engine();
    let set = SegmentSet::open(&library.vectors).unwrap();
    // Current indexes stamp textHash on one document per book. Compare fingerprints
    // through the public book collector, which also supports older dense columns.
    // These fixtures are text books; a missing/zero fingerprint must not be skipped.
    for (_, _, path, _, _) in default_books() {
        let hash = engine.get_book_text_fingerprint(path.to_string()).unwrap();
        assert_ne!(
            hash, 0,
            "the text book has a verifiable source fingerprint: {path}"
        );
        assert_eq!(
            set.book_source_hash(path),
            Some(hash),
            "published metadata must allow unchanged-book detection: {path}"
        );
    }
}

/// The codec a [`Pipeline`]'s releases are assembled in: the anchor family's, segment
/// format 2, or the windows family's, format 3 with 8-byte keys.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ReleaseCodec {
    I8SymVec,
    Rot,
}

/// Releases made as the publishing pipeline makes them, one library version at a time: the
/// version's index, its plan split against the previous ledger, the new keys embedded by the
/// stand-in into one warehouse, and a base or a delta assembled from both.
struct Pipeline {
    root: TempDir,
    model_file: PathBuf,
    model: ModelIdentity,
    warehouse: PathBuf,
    codec: ReleaseCodec,
    /// The cosine a short line needs to share a neighbour's vector in the base, if any.
    alias_threshold: Option<f32>,
    /// Each release's directory, `segment.oxv` and `release.json`, in order.
    releases: Vec<PathBuf>,
}

impl Pipeline {
    fn new(codec: ReleaseCodec) -> Self {
        use otzaria_semantic_search::distribution::warehouse::{Warehouse, WarehouseIdentity};
        let root = TempDir::new().unwrap();
        let model_file = mock::write_stub_onnx_package(&root.path().join("model"));
        let model = mock_model(&model_file, &production_chunking());
        let warehouse = root.path().join("warehouse");
        Warehouse::create(
            &warehouse,
            WarehouseIdentity::of(&model, &model.query_packages[0]),
        )
        .unwrap();
        Self {
            root,
            model_file,
            model,
            warehouse,
            codec,
            alias_threshold: None,
            releases: Vec::new(),
        }
    }

    fn index(&self, version: u32) -> PathBuf {
        self.root.path().join(format!("index-{version}"))
    }

    /// Release `version` of `books`: a base for the first, a delta from the last after.
    fn release(&mut self, version: u32, books: &[Book]) -> PathBuf {
        use otzaria_semantic_search::distribution::assemble::{
            assemble, fit_rot_i8i4, AssembleRequest, EpochChoice, ROTATION_SAMPLE,
        };
        use otzaria_semantic_search::distribution::ledger::Ledger;
        use otzaria_semantic_search::distribution::package::PackageKind;
        use otzaria_semantic_search::distribution::plan::{EmbedManifest, Plan};
        use otzaria_semantic_search::distribution::shard::{
            embed_shard, ShardPolicy, WorkerInfo, MODE_MOCK,
        };
        use otzaria_semantic_search::distribution::warehouse::Warehouse;
        use otzaria_semantic_search::semantic::backend::Pooling;
        use otzaria_semantic_search::semantic::embedding::{
            EmbeddingConfig, EmbeddingDeployment, EmbeddingRuntime,
        };
        use otzaria_semantic_search::semantic::oxv::codec::CodecSpec;
        use search_engine::semantic_plan::{export_plan, PlanExport};
        const CREATED_AT: &str = "2026-10-01T00:00:00Z";

        let index = self.index(version);
        std::fs::create_dir_all(&index).unwrap();
        add_books(&mut SearchEngine::new(index.to_str().unwrap()), books);
        let previous = self
            .releases
            .last()
            .map(|dir| Ledger::open(dir, Some(version - 1)).unwrap());
        let plan = self.root.path().join(format!("plan-{version}"));
        export_plan(PlanExport {
            index_path: index,
            out_dir: plan.clone(),
            library_version: version,
            library_release_tag: format!("v{version}-20261001000000"),
            model: self.model.clone(),
            passage_package: self.model.query_packages[0].clone(),
            previous: previous.as_ref(),
            warehouse: Some(&Warehouse::open(&self.warehouse).unwrap()),
            created_at: CREATED_AT.to_string(),
        })
        .unwrap();
        let embed = EmbedManifest::read(&plan).unwrap();
        if embed.records > 0 {
            let mut runtime = EmbeddingRuntime::with_deployment(
                EmbeddingConfig {
                    model_path: self.model_file.clone(),
                    embedding_dim: self.model.embedding_dim,
                    pooling: Pooling::parse(&self.model.pooling).unwrap(),
                    max_tokens: self.model.max_tokens,
                    batch_size: 16,
                },
                EmbeddingDeployment::default(),
            );
            runtime.load().unwrap();
            let shard = self.root.path().join(format!("shard-{version}"));
            let worker = WorkerInfo {
                name: "pipeline-test".to_string(),
                version: "1".to_string(),
                device: "cpu".to_string(),
                ep: "cpu".to_string(),
                mode: MODE_MOCK.to_string(),
            };
            embed_shard(
                &plan,
                &embed,
                0,
                embed.records,
                &runtime,
                16,
                worker,
                &shard,
            )
            .unwrap();
            Warehouse::open_for_append(&self.warehouse)
                .unwrap()
                .add_shards(
                    Some(&plan),
                    &[shard],
                    &ShardPolicy {
                        allow_non_semantic: true,
                    },
                    CREATED_AT.to_string(),
                )
                .unwrap();
        }
        let out = self.root.path().join(format!("release-{version}"));
        let epoch = match (&previous, self.codec) {
            (Some(_), _) => EpochChoice::Previous,
            (None, ReleaseCodec::I8SymVec) => EpochChoice::New(CodecSpec::I8SymVec),
            // Fitted as `fit-rotation` fits it: three quarters of the stand-in's components
            // in int8, the rest in 4 bits.
            (None, ReleaseCodec::Rot) => EpochChoice::Given(
                fit_rot_i8i4(
                    &Warehouse::open(&self.warehouse).unwrap(),
                    ROTATION_SAMPLE,
                    48,
                    16,
                )
                .unwrap(),
            ),
        };
        assemble(&AssembleRequest {
            plan: &Plan::open(&plan).unwrap(),
            warehouse: &Warehouse::open(&self.warehouse).unwrap(),
            kind: if previous.is_some() {
                PackageKind::Delta
            } else {
                PackageKind::Base
            },
            previous: previous.as_ref(),
            epoch,
            out_dir: out.clone(),
            created_at: CREATED_AT.to_string(),
            built_by: None,
            // A delta takes its chain's.
            alias_threshold: self.alias_threshold.filter(|_| previous.is_none()),
        })
        .unwrap();
        self.releases.push(out.clone());
        out
    }

    /// What installing the release at `package` into `vectors` takes, as published.
    fn install_input(&self, vectors: &Path, package: &Path) -> SemanticVectorsInstallInput {
        let (segment, manifest, digest) = release(package);
        SemanticVectorsInstallInput {
            vectors_dir: dir_string(vectors),
            segment_path: dir_string(&segment),
            manifest_json: manifest,
            published_manifest_sha256: Some(digest),
            model_identity_json: serde_json::to_string(&self.model).unwrap(),
            update_from_identity_digest: None,
        }
    }
}

/// Every segment of the set at `vectors` is in the format `codec` writes, keys and all.
fn assert_segment_format(vectors: &Path, codec: ReleaseCodec) {
    use otzaria_semantic_search::semantic::oxv::reader::Segment;
    let expected = match codec {
        ReleaseCodec::I8SymVec => (2, 16),
        ReleaseCodec::Rot => (3, 8),
    };
    let mut segments = 0;
    for entry in std::fs::read_dir(vectors.join("segments")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "oxv") {
            let segment = Segment::open(&path).unwrap();
            assert_eq!(
                (segment.format_version(), segment.key_len()),
                expected,
                "{codec:?}: {}",
                path.display()
            );
            assert!(segment
                .keys()
                .all(|key| key.is_narrow() == (expected.1 == 8)));
            segments += 1;
        }
    }
    assert!(
        segments > 0,
        "{codec:?}: no segment at {}",
        vectors.display()
    );
}

/// A base and the deltas after it install through the API in order, in either store this
/// build reads: each reports its kind and library version, a delta installed again is
/// already applied, and one that does not follow the set is refused by the version it
/// starts from. The set then serves and compacts, and every line comes back where the
/// newest library has it — in format 3, resolved by the eight bytes its keys keep.
#[test]
fn releases_of_either_store_install_in_order_serve_and_compact() {
    const LONG: &str = "/books/long.txt";
    let long = qa_window_copy_line();
    let long_book = |text: String| -> Book { ("ארוך", "/ארוך", LONG, 2, text) };
    let genesis =
        |text: String| -> Book { ("בראשית", "/מקרא/תורה", GENESIS, 0, text) };
    let berachot = |text: String| -> Book {
        ("משנה ברכות", "/משנה/זרעים", BERACHOT, 1, text)
    };
    let v30 = vec![
        genesis(GENESIS_TEXT.to_string()),
        berachot(BERACHOT_TEXT.to_string()),
        long_book(long.clone()),
    ];
    // Lines inserted above the probe and above the long line move their records.
    let v31 = vec![
        genesis(format!("שורה חדשה בראש הספר לפני כל השאר\n{GENESIS_TEXT}")),
        berachot(BERACHOT_TEXT.to_string()),
        long_book(format!("שורה חדשה לפני השורה הארוכה והרחבה\n{long}")),
    ];
    let mut v32 = v31.clone();
    v32[1] = berachot(format!(
        "{BERACHOT_TEXT}\nומשעה שהכהנים טובלין ואוכלין בתרומתן"
    ));
    let target = {
        use otzaria_semantic_search::semantic::chunk_key::LineRef;
        use otzaria_semantic_search::semantic::chunker::Chunker;
        Chunker::new(production_chunking())
            .unwrap()
            .embedded_windows(
                &[LineRef {
                    text: &long,
                    section: 0,
                }],
                0,
            )
            .swap_remove(2)
    };
    let window_query = target
        .text
        .strip_prefix(otzaria_semantic_search::semantic::recipe::PASSAGE_PREFIX)
        .unwrap()
        .to_string();

    for codec in [ReleaseCodec::I8SymVec, ReleaseCodec::Rot] {
        let mut pipeline = Pipeline::new(codec);
        let base = pipeline.release(LIBRARY_VERSION, &v30);
        let next = pipeline.release(LIBRARY_VERSION + 1, &v31);
        let last = pipeline.release(LIBRARY_VERSION + 2, &v32);
        let engine = SearchEngine::new(pipeline.index(LIBRARY_VERSION + 2).to_str().unwrap());
        let token = SemanticCancellationToken::new();
        let vectors = pipeline.root.path().join("vectors");
        let install = |package: &Path| {
            engine.install_semantic_vectors(pipeline.install_input(&vectors, package), &token)
        };

        let report = install(&base).unwrap();
        assert_eq!(
            (report.kind, report.library_version, report.already_applied),
            (SemanticVectorsPackageKind::Base, LIBRARY_VERSION, false),
            "{codec:?}"
        );
        // Re-anchored on an index whose lines moved, as one of the base's version: the
        // records below an inserted line move, a window's with its parent's anchor.
        let forced = SemanticCompactionPolicy {
            force: true,
            ..SemanticCompactionPolicy::defaults()
        };
        let anchored = engine
            .compact_semantic_vectors(
                dir_string(&vectors),
                Some(LIBRARY_VERSION),
                Some(forced.clone()),
                &token,
            )
            .unwrap();
        assert!(anchored.compacted, "{codec:?}: {}", anchored.reason);
        assert!(
            anchored.hints_refreshed >= 2,
            "{codec:?}: {}",
            anchored.reason
        );
        assert_eq!(anchored.records_pruned, 0, "{codec:?}");
        assert_segment_format(&vectors, codec);

        let Err(off_chain) = install(&last) else {
            panic!("{codec:?}: a delta that does not follow the set must be refused");
        };
        assert_eq!(
            (off_chain.kind, off_chain.field.as_deref()),
            (
                SemanticErrorKind::ArtifactIncompatible,
                Some("delta.from_library_version")
            ),
            "{codec:?}: {}",
            off_chain.message
        );
        let info = engine.semantic_vectors_info(dir_string(&vectors)).unwrap();
        assert_eq!(
            (info.generation, info.library_version),
            (anchored.generation, LIBRARY_VERSION),
            "{codec:?}: a refused delta changes nothing"
        );

        let delta = install(&next).unwrap();
        assert_eq!(
            (delta.kind, delta.library_version, delta.already_applied),
            (
                SemanticVectorsPackageKind::Delta,
                LIBRARY_VERSION + 1,
                false
            ),
            "{codec:?}"
        );
        assert!(delta.generation > anchored.generation);
        let again = install(&next).unwrap();
        assert_eq!(
            (again.kind, again.library_version, again.already_applied),
            (SemanticVectorsPackageKind::Delta, LIBRARY_VERSION + 1, true),
            "{codec:?}"
        );
        let delta = install(&last).unwrap();
        assert_eq!(
            (delta.kind, delta.library_version, delta.already_applied),
            (
                SemanticVectorsPackageKind::Delta,
                LIBRARY_VERSION + 2,
                false
            ),
            "{codec:?}"
        );
        assert_eq!(delta.segments, 3, "{codec:?}");
        assert_segment_format(&vectors, codec);

        engine
            .open_semantic_artifact(SemanticArtifactInput {
                vectors_dir: dir_string(&vectors),
                model_path: dir_string(&pipeline.model_file),
                model_identity_json: serde_json::to_string(&pipeline.model).unwrap(),
                onnx_runtime_path: None,
                scan_threads: None,
            })
            .unwrap();
        let serves = |when: &str| {
            assert_eq!(
                semantic_lines(&engine, PROBE_LINE, &[]).first(),
                Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 4)),
                "{codec:?} {when}"
            );
            let response = search(
                &engine,
                &window_query,
                &[],
                SemanticRetrievalMode::SemanticOnly,
            );
            let hit = response
                .results
                .first()
                .unwrap_or_else(|| panic!("{codec:?} {when}: no result for the window"));
            assert_eq!(
                (hit.file_path.as_str(), hit.segment, hit.matched_window),
                (LONG, 1, target.ordinal),
                "{codec:?} {when}"
            );
        };
        serves("after the deltas");

        let compacted = engine
            .compact_semantic_vectors(
                dir_string(&vectors),
                Some(LIBRARY_VERSION + 2),
                Some(forced),
                &token,
            )
            .unwrap();
        assert!(compacted.compacted, "{codec:?}: {}", compacted.reason);
        assert_eq!(compacted.records_pruned, 0, "{codec:?}");
        let info = engine.semantic_vectors_info(dir_string(&vectors)).unwrap();
        assert_eq!(
            (info.segments.len(), info.library_version),
            (1, LIBRARY_VERSION + 2),
            "{codec:?}"
        );
        assert_eq!(info.segments[0].kind, SemanticVectorsPackageKind::Compacted);
        assert_segment_format(&vectors, codec);
        serves("after compaction");
    }
}

/// A short line that shares a neighbour's vector in a format-3 set is found through that
/// vector, and where the line whose vector it shares is shown, it is left out rather than
/// shown twice: in its book, and in a book it was copied into since, under that book's
/// filter. It counts as covered.
#[test]
fn a_short_line_sharing_a_neighbours_vector_is_found_through_it() {
    use otzaria_semantic_search::semantic::chunk_key::LineRef;
    use otzaria_semantic_search::semantic::chunker::Chunker;
    use otzaria_semantic_search::semantic::recipe::PASSAGE_PREFIX;
    const SHORT: &str = "/books/short.txt";
    const COPY: &str = "/books/copy.txt";
    let lines: Vec<String> = [
        "הלכות שבת פרק ראשון בדיני הוצאה",
        "יציאות השבת שתים שהן ארבע בפנים",
        "ושתים שהן ארבע בחוץ כיצד העני עומד",
        "בחוץ ובעל הבית",
        "בפנים פשט העני את ידו לפנים ונתן",
        "לתוך ידו של בעל הבית או שנטל מתוכה",
    ]
    .map(str::to_string)
    .to_vec();
    let mut pipeline = Pipeline::new(ReleaseCodec::Rot);
    pipeline.alias_threshold = Some(0.5);
    let base = pipeline.release(
        LIBRARY_VERSION,
        &[("שבת", "/משנה", SHORT, 0, lines.join("\n"))],
    );
    let segment =
        otzaria_semantic_search::semantic::oxv::reader::Segment::open(&base.join("segment.oxv"))
            .unwrap();
    let aliases: Vec<_> = segment.occurrences().filter(|row| row.is_alias()).collect();
    assert_eq!(
        aliases.iter().map(|row| row.hint).collect::<Vec<_>>(),
        [3],
        "the short line, and only it, shares a neighbour's vector"
    );
    drop(segment);

    // The library since: the short line and its context copied into another category.
    let device = pipeline.root.path().join("device");
    std::fs::create_dir_all(&device).unwrap();
    add_books(
        &mut SearchEngine::new(device.to_str().unwrap()),
        &[
            ("שבת", "/משנה", SHORT, 0, lines.join("\n")),
            ("העתק", "/העתק", COPY, 1, lines[1..].join("\n")),
        ],
    );
    let engine = SearchEngine::new(device.to_str().unwrap());
    let token = SemanticCancellationToken::new();
    let vectors = pipeline.root.path().join("vectors");
    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &base), &token)
        .unwrap();
    engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir_string(&vectors),
            model_path: dir_string(&pipeline.model_file),
            model_identity_json: serde_json::to_string(&pipeline.model).unwrap(),
            onnx_runtime_path: None,
            scan_threads: None,
        })
        .unwrap();

    let refs: Vec<LineRef<'_>> = lines
        .iter()
        .map(|text| LineRef { text, section: 0 })
        .collect();
    let embedded = Chunker::new(production_chunking())
        .unwrap()
        .embedded_text(&refs, 3)
        .unwrap();
    let query = embedded.strip_prefix(PASSAGE_PREFIX).unwrap_or(&embedded);
    let found = |facets: &[&str]| {
        let response = search(&engine, query, facets, SemanticRetrievalMode::SemanticOnly);
        assert!(
            response.fallback_reason.is_none(),
            "{:?}",
            response.fallback_reason
        );
        response.results
    };

    let values = search_engine::semantic_keys::column_values(&refs);
    let owner = values
        .iter()
        .position(|&value| value == aliases[0].key.column_value())
        .expect("the line whose vector it shares") as u64;
    // Whether the owner's line is a row, and whether the short line is.
    let rows = |results: &[search_engine::api::search_engine::SemanticSearchResult],
                book: &str,
                owner: u64,
                short: u64| {
        let at = |segment, window: Option<u8>| {
            results.iter().any(|hit| {
                hit.file_path == book
                    && hit.segment == segment
                    && window.is_none_or(|window| hit.matched_window == window)
            })
        };
        (at(owner, Some(0)), at(short, None))
    };
    assert_eq!(
        rows(&found(&[]), SHORT, owner, 3),
        (true, false),
        "the line whose vector it shares stands for the short line"
    );
    // The copy lacks the book's first line: each of its lines is one before.
    assert_eq!(
        rows(&found(&["/העתק"]), COPY, owner - 1, 2),
        (true, false),
        "and so does its copy, under the copy's book filter"
    );

    let coverage = engine
        .semantic_coverage(dir_string(&vectors), &token)
        .unwrap();
    assert_eq!(coverage.covered_lines, coverage.live_keyed_lines);

    // Re-anchored by a forced compaction on the index of the set's version: the alias stays.
    let compacted = engine
        .compact_semantic_vectors(
            dir_string(&vectors),
            Some(LIBRARY_VERSION),
            Some(SemanticCompactionPolicy {
                force: true,
                ..SemanticCompactionPolicy::defaults()
            }),
            &token,
        )
        .unwrap();
    assert!(compacted.compacted, "{}", compacted.reason);
    assert_eq!(compacted.records_pruned, 0);
    let mut kept = Vec::new();
    for entry in std::fs::read_dir(vectors.join("segments")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "oxv") {
            let segment =
                otzaria_semantic_search::semantic::oxv::reader::Segment::open(&path).unwrap();
            kept.extend(
                segment
                    .occurrences()
                    .filter(|row| row.is_alias())
                    .map(|row| (row.hint, row.anchor)),
            );
        }
    }
    kept.dedup();
    assert_eq!(kept, [(3, aliases[0].anchor)], "the alias row is kept");
    assert_eq!(rows(&found(&[]), SHORT, owner, 3), (true, false));
}

/// A short line whose vector is the line after it, copied with its context into another
/// book: under that book's filter the line after it comes back as itself, and stands for
/// the short line — the record of the shared text, which comes first among the hit's
/// records, does not take the short line's place for the line next to it.
#[test]
fn a_copied_short_line_is_not_taken_by_the_line_whose_vector_it_shares() {
    use otzaria_semantic_search::semantic::chunk_key::LineRef;
    const SHORT: &str = "/books/short.txt";
    const COPY: &str = "/books/copy.txt";
    // The lines before the short one are short too, and the long line after it holds most of
    // its context's words: that is the vector it shares.
    let after = "ובעל הבית בפנים פשט העני את ידו לפנים ונתן לתוך ידו של בעל הבית או שנטל \
                 מתוכה והוציא העני חייב ובעל הבית פטור פשט בעל הבית את ידו לחוץ ונתן";
    let lines: Vec<String> = [
        "הלכות שבת פרק ראשון בדיני הוצאה",
        "יציאות השבת",
        "שתים שהן ארבע",
        "בחוץ ובעל הבית",
        after,
        "לתוך ידו של העני או שנטל מתוכה",
    ]
    .map(str::to_string)
    .to_vec();
    let refs: Vec<LineRef<'_>> = lines
        .iter()
        .map(|text| LineRef { text, section: 0 })
        .collect();
    let values = search_engine::semantic_keys::column_values(&refs);
    let mut pipeline = Pipeline::new(ReleaseCodec::Rot);
    pipeline.alias_threshold = Some(0.3);
    // The shared text also has a record in a book that sorts before the short line's.
    let other: Book = ("אחר", "/אחר", "/books/a-other.txt", 2, after.to_string());
    let base = pipeline.release(
        LIBRARY_VERSION,
        &[("שבת", "/משנה", SHORT, 0, lines.join("\n")), other.clone()],
    );
    let segment =
        otzaria_semantic_search::semantic::oxv::reader::Segment::open(&base.join("segment.oxv"))
            .unwrap();
    let aliases: Vec<_> = segment.occurrences().filter(|row| row.is_alias()).collect();
    drop(segment);
    let alias = aliases
        .iter()
        .find(|row| row.hint == 3)
        .expect("the short line shares a vector");
    assert_eq!(
        alias.key.column_value(),
        values[4],
        "the short line shares the vector of the line after it"
    );

    let device = pipeline.root.path().join("device");
    std::fs::create_dir_all(&device).unwrap();
    add_books(
        &mut SearchEngine::new(device.to_str().unwrap()),
        &[
            ("שבת", "/משנה", SHORT, 0, lines.join("\n")),
            ("העתק", "/העתק", COPY, 1, lines[1..].join("\n")),
            other,
        ],
    );
    let engine = SearchEngine::new(device.to_str().unwrap());
    let token = SemanticCancellationToken::new();
    let vectors = pipeline.root.path().join("vectors");
    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &base), &token)
        .unwrap();
    engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir_string(&vectors),
            model_path: dir_string(&pipeline.model_file),
            model_identity_json: serde_json::to_string(&pipeline.model).unwrap(),
            onnx_runtime_path: None,
            scan_threads: None,
        })
        .unwrap();
    let response = search(
        &engine,
        after,
        &["/העתק"],
        SemanticRetrievalMode::SemanticOnly,
    );
    assert!(
        response.fallback_reason.is_none(),
        "{:?}",
        response.fallback_reason
    );
    let mut copied: Vec<(u64, u8)> = response
        .results
        .iter()
        .filter(|hit| hit.file_path == COPY && (2..=3).contains(&hit.segment))
        .map(|hit| (hit.segment, hit.matched_window))
        .collect();
    copied.sort_unstable();
    assert_eq!(copied, [(3, 0)]);
}

/// A release that declares a store no build writes — format 3 in the anchor codec, or the
/// rotated codec in format 2 — is refused by the store field that differs from what this
/// build reads, and nothing is installed.
#[test]
fn a_release_declaring_a_mixed_store_is_refused_by_its_store_field() {
    for (codec, edit, field) in [
        (
            ReleaseCodec::I8SymVec,
            ("store_format_version", serde_json::json!(3)),
            "store.store_format_version",
        ),
        (
            ReleaseCodec::Rot,
            ("store_format_version", serde_json::json!(2)),
            "store.vector_precision",
        ),
    ] {
        let mut pipeline = Pipeline::new(codec);
        let base = pipeline.release(LIBRARY_VERSION, &default_books());
        let engine = SearchEngine::new(pipeline.index(LIBRARY_VERSION).to_str().unwrap());
        let vectors = pipeline.root.path().join("vectors");
        let mut input = pipeline.install_input(&vectors, &base);
        let mut manifest: serde_json::Value = serde_json::from_str(&input.manifest_json).unwrap();
        manifest["identity"]["store"][edit.0] = edit.1;
        input.manifest_json = serde_json::to_string(&manifest).unwrap();
        input.published_manifest_sha256 = None;
        let Err(error) = engine.install_semantic_vectors(input, &SemanticCancellationToken::new())
        else {
            panic!("{codec:?}: a mixed store must be refused");
        };
        assert_eq!(
            (error.kind, error.field.as_deref()),
            (SemanticErrorKind::ArtifactIncompatible, Some(field)),
            "{codec:?}: {}",
            error.message
        );
        assert!(
            !engine
                .semantic_vectors_info(dir_string(&vectors))
                .unwrap()
                .present,
            "{codec:?}: nothing is installed"
        );
    }
}

/// A delta appended to the set by another tool covers the books it brings, and changes the
/// set key a cached answer is kept under.
#[test]
fn an_appended_delta_changes_the_covered_books_and_the_set_key() {
    const ADDED: &str = "/books/added.txt";
    let mut pipeline = Pipeline::new(ReleaseCodec::I8SymVec);
    let base = pipeline.release(LIBRARY_VERSION, &default_books());
    let mut books = default_books();
    books.push((
        "ספר שנוסף",
        "/אחר",
        ADDED,
        2,
        "שורה שנוספה לספרייה במהדורה הבאה שלה".to_string(),
    ));
    let delta = pipeline.release(LIBRARY_VERSION + 1, &books);
    let engine = SearchEngine::new(pipeline.index(LIBRARY_VERSION + 1).to_str().unwrap());
    // Another tool, on another index, installs into the set this engine reads.
    let other = SearchEngine::new(pipeline.index(LIBRARY_VERSION).to_str().unwrap());
    let vectors = pipeline.root.path().join("vectors");
    let token = SemanticCancellationToken::new();
    other
        .install_semantic_vectors(pipeline.install_input(&vectors, &base), &token)
        .unwrap();
    let before = engine
        .semantic_covered_books(dir_string(&vectors), &token)
        .unwrap();
    assert_eq!(before.file_paths, [BERACHOT, GENESIS].map(str::to_string));
    assert_eq!(before.vectors_library_version, LIBRARY_VERSION);

    other
        .install_semantic_vectors(pipeline.install_input(&vectors, &delta), &token)
        .unwrap();
    let after = engine
        .semantic_covered_books(dir_string(&vectors), &token)
        .unwrap();
    assert_eq!(
        after.file_paths,
        [ADDED, BERACHOT, GENESIS].map(str::to_string)
    );
    assert_eq!(after.vectors_library_version, LIBRARY_VERSION + 1);
    assert!(after.generation > before.generation);
    assert_ne!(after.set_key, before.set_key);
}

/// A base of both books and a delta that removes Genesis, and the set directory to install
/// them into: the base's index, which still holds Genesis, is the one read.
fn set_with_genesis_removed(pipeline: &mut Pipeline) -> (PathBuf, PathBuf, PathBuf) {
    let base = pipeline.release(LIBRARY_VERSION, &default_books());
    let delta = pipeline.release(LIBRARY_VERSION + 1, &default_books()[1..]);
    let vectors = pipeline.root.path().join("vectors");
    (base, delta, vectors)
}

/// The books of the set at `vectors`, as `engine` lists them.
fn covered_books(engine: &SearchEngine, vectors: &Path) -> SemanticCoveredBooks {
    engine
        .semantic_covered_books(dir_string(vectors), &SemanticCancellationToken::new())
        .unwrap()
}

/// A book a delta removed is not covered while its tombstoned vectors are still on disk,
/// nor after a compaction drops them; the compaction changes the set key and not the books.
#[test]
fn a_book_a_delta_removed_is_not_covered_before_or_after_compaction() {
    let mut pipeline = Pipeline::new(ReleaseCodec::I8SymVec);
    let (base, delta, vectors) = set_with_genesis_removed(&mut pipeline);
    let engine = SearchEngine::new(pipeline.index(LIBRARY_VERSION).to_str().unwrap());
    let token = SemanticCancellationToken::new();
    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &base), &token)
        .unwrap();
    let before = covered_books(&engine, &vectors);
    assert_eq!(before.file_paths, [BERACHOT, GENESIS].map(str::to_string));
    let keyed = engine
        .semantic_coverage(dir_string(&vectors), &token)
        .unwrap()
        .live_keyed_lines;

    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &delta), &token)
        .unwrap();
    let info = engine.semantic_vectors_info(dir_string(&vectors)).unwrap();
    assert!(info.slots_dead > 0, "the delta tombstones Genesis");
    let removed = covered_books(&engine, &vectors);
    assert_eq!(removed.file_paths, [BERACHOT].map(str::to_string));
    assert!(!removed.recovered_from_previous);
    assert_ne!(removed.set_key, before.set_key);
    let coverage = engine
        .semantic_coverage(dir_string(&vectors), &token)
        .unwrap();
    assert_eq!(
        (
            coverage.live_keyed_lines,
            coverage.covered_lines,
            coverage.books_live,
            coverage.books_covered
        ),
        (keyed, 1, 2, 1),
        "only Berachot's one line is covered"
    );

    let compaction = engine
        .compact_semantic_vectors(
            dir_string(&vectors),
            None,
            Some(SemanticCompactionPolicy {
                force: true,
                ..SemanticCompactionPolicy::defaults()
            }),
            &token,
        )
        .unwrap();
    assert!(compaction.compacted, "{}", compaction.reason);
    let compacted = covered_books(&engine, &vectors);
    assert_eq!(compacted.file_paths, removed.file_paths);
    assert_ne!(compacted.set_key, removed.set_key);
    assert!(compacted.generation > removed.generation);
}

/// When `CURRENT` does not open, the books are those of `PREVIOUS`, under its set key, and
/// the answer says so; with neither, the set is corrupt.
#[test]
fn a_fallback_to_previous_lists_the_previous_generations_books() {
    let mut pipeline = Pipeline::new(ReleaseCodec::I8SymVec);
    let (base, delta, vectors) = set_with_genesis_removed(&mut pipeline);
    let engine = SearchEngine::new(pipeline.index(LIBRARY_VERSION).to_str().unwrap());
    let token = SemanticCancellationToken::new();
    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &base), &token)
        .unwrap();
    let previous = covered_books(&engine, &vectors);
    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &delta), &token)
        .unwrap();
    assert_eq!(
        covered_books(&engine, &vectors).file_paths,
        [BERACHOT].map(str::to_string)
    );

    std::fs::write(vectors.join("CURRENT"), "not a pointer").unwrap();
    let fallback = covered_books(&engine, &vectors);
    assert_eq!(fallback.file_paths, [BERACHOT, GENESIS].map(str::to_string));
    assert_eq!(
        (&fallback.set_key, fallback.generation),
        (&previous.set_key, previous.generation)
    );
    assert!(fallback.recovered_from_previous && !previous.recovered_from_previous);

    std::fs::write(vectors.join("PREVIOUS"), "not a pointer").unwrap();
    let corrupt = engine
        .semantic_covered_books(dir_string(&vectors), &token)
        .err()
        .expect("neither generation opens");
    assert_eq!(
        corrupt.kind,
        SemanticErrorKind::ArtifactCorrupt,
        "{}",
        corrupt.message
    );
    let corrupt = engine
        .semantic_coverage(dir_string(&vectors), &token)
        .err()
        .expect("neither generation opens");
    assert_eq!(corrupt.kind, SemanticErrorKind::ArtifactCorrupt);
}

#[test]
fn releases_with_previous_line_text_recipes_are_refused_before_installation() {
    for previous in [1, 2, 3] {
        let mut pipeline = Pipeline::new(ReleaseCodec::I8SymVec);
        let base = pipeline.release(LIBRARY_VERSION, &default_books());
        let engine = SearchEngine::new(pipeline.index(LIBRARY_VERSION).to_str().unwrap());
        let vectors = pipeline.root.path().join("vectors");
        let mut input = pipeline.install_input(&vectors, &base);
        let mut manifest: serde_json::Value = serde_json::from_str(&input.manifest_json).unwrap();
        assert_eq!(manifest["identity"]["text"]["line_text_version"], 4);
        manifest["identity"]["text"]["line_text_version"] = serde_json::json!(previous);
        input.manifest_json = serde_json::to_string(&manifest).unwrap();
        input.published_manifest_sha256 = None;
        let Err(error) = engine.install_semantic_vectors(input, &SemanticCancellationToken::new())
        else {
            panic!("vectors built under the previous line recipe must be refused");
        };
        assert_eq!(error.kind, SemanticErrorKind::ArtifactIncompatible);
        assert_eq!(error.field.as_deref(), Some("text.line_text_version"));
        assert!(
            !engine
                .semantic_vectors_info(dir_string(&vectors))
                .unwrap()
                .present
        );
    }
}

/// A short line repeated with its context: in each block the line whose vector it shares
/// stands for it, and every page agrees on the list and its total.
#[test]
fn repeated_alias_in_public_search() {
    use otzaria_semantic_search::semantic::chunk_key::LineRef;
    use otzaria_semantic_search::semantic::chunker::Chunker;
    use otzaria_semantic_search::semantic::oxv::occurrence::ALIAS_WINDOW;
    use otzaria_semantic_search::semantic::recipe::PASSAGE_PREFIX;
    const BOOK: &str = "/books/short.txt";
    let block: Vec<String> = [
        "הלכות שבת פרק ראשון בדיני הוצאה",
        "יציאות השבת שתים שהן ארבע בפנים",
        "ושתים שהן ארבע בחוץ כיצד העני עומד",
        "בחוץ ובעל הבית",
        "בפנים פשט העני את ידו לפנים ונתן",
        "לתוך ידו של בעל הבית או שנטל מתוכה",
    ]
    .map(str::to_string)
    .to_vec();
    let lines = [block.clone(), block].concat();
    let mut pipeline = Pipeline::new(ReleaseCodec::Rot);
    pipeline.alias_threshold = Some(0.5);
    let base = pipeline.release(
        LIBRARY_VERSION,
        &[("שבת", "/משנה", BOOK, 0, lines.join("\n"))],
    );
    let segment =
        otzaria_semantic_search::semantic::oxv::reader::Segment::open(&base.join("segment.oxv"))
            .unwrap();
    let aliases: Vec<_> = segment.occurrences().filter(|row| row.is_alias()).collect();
    assert_eq!(aliases.len(), 1, "writer deduplicates equal alias anchors");
    let vectors = pipeline.root.path().join("vectors");
    let engine = SearchEngine::new(pipeline.index(LIBRARY_VERSION).to_str().unwrap());
    let token = SemanticCancellationToken::new();
    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &base), &token)
        .unwrap();
    // The short line has no slot of its own: its alias covers it.
    let coverage = engine
        .semantic_coverage(dir_string(&vectors), &token)
        .unwrap();
    assert_eq!(coverage.covered_lines, coverage.live_keyed_lines);
    engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir_string(&vectors),
            model_path: dir_string(&pipeline.model_file),
            model_identity_json: serde_json::to_string(&pipeline.model).unwrap(),
            onnx_runtime_path: None,
            scan_threads: None,
        })
        .unwrap();
    let refs: Vec<LineRef<'_>> = lines
        .iter()
        .map(|text| LineRef { text, section: 0 })
        .collect();
    let embedded = Chunker::new(production_chunking())
        .unwrap()
        .embedded_text(&refs, 3)
        .unwrap();
    let query = embedded.strip_prefix(PASSAGE_PREFIX).unwrap_or(&embedded);
    let response = engine
        .search_semantic(
            query.to_string(),
            vec![],
            100,
            0,
            SemanticLexicalMode::Exact,
            0,
            SemanticRetrievalMode::SemanticOnly,
            None,
            false,
            false,
            None,
            &token,
            None,
        )
        .unwrap();
    assert!(
        response.fallback_reason.is_none(),
        "{:?}",
        response.fallback_reason
    );
    let values = search_engine::semantic_keys::column_values(&refs);
    let owner = values
        .iter()
        .position(|&value| value == aliases[0].key.column_value())
        .unwrap() as u64;
    for (owner, short) in [(owner, 3), (owner + 6, 9)] {
        assert!(
            response.results.iter().any(|hit| hit.file_path == BOOK
                && hit.segment == owner
                && hit.matched_window == 0),
            "the line whose vector it shares at {owner}"
        );
        assert!(
            !response
                .results
                .iter()
                .any(|hit| hit.file_path == BOOK && hit.segment == short),
            "stands for the short line at {short}"
        );
    }
    assert!(response
        .results
        .iter()
        .all(|hit| hit.matched_window != ALIAS_WINDOW));

    // Left out before paging: pages of one line make up the same list, under the same total.
    let page = |offset: u32| {
        engine
            .search_semantic(
                query.to_string(),
                vec![],
                1,
                offset,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::SemanticOnly,
                None,
                false,
                false,
                None,
                &token,
                None,
            )
            .unwrap()
    };
    let key = |hit: &search_engine::api::search_engine::SemanticSearchResult| {
        (hit.file_path.clone(), hit.segment, hit.matched_window)
    };
    let mut paged = Vec::new();
    for offset in 0..response.results.len() as u32 + 1 {
        let page = page(offset);
        assert_eq!(page.total_count, response.total_count, "offset {offset}");
        paged.extend(page.results.iter().map(key));
    }
    assert_eq!(paged, response.results.iter().map(key).collect::<Vec<_>>());
}

#[test]
fn compaction_preserves_alias_after_neighbour_tail_changes() {
    use otzaria_semantic_search::semantic::chunk_key::{ChunkKey, LineRef};
    use otzaria_semantic_search::semantic::chunker::Chunker;
    use otzaria_semantic_search::semantic::oxv::occurrence::ALIAS_WINDOW;
    use search_engine::api::search_engine::{SemanticHighlightTarget, SemanticRankingOptions};
    const BOOK: &str = "/books/short.txt";
    let before = "תורה ".repeat(94).trim().to_string();
    let mut words = vec!["תורה"; 101];
    words.splice(93..93, ["דבר", "מה"]);
    let after = words.join(" ");
    let lines = vec![
        before,
        "דבר מה".to_string(),
        after.clone(),
        "או".to_string(),
    ];
    let chunker = Chunker::new(production_chunking()).unwrap();
    let key = |texts: &[String], at: usize| {
        let refs: Vec<_> = texts
            .iter()
            .map(|text| LineRef { text, section: 0 })
            .collect();
        ChunkKey::of(&chunker.embedded_text(&refs, at).unwrap()).narrowed()
    };
    assert_ne!(key(&lines, 1), key(&lines, 2));
    let mut pipeline = Pipeline::new(ReleaseCodec::Rot);
    pipeline.alias_threshold = Some(0.99);
    let base = pipeline.release(
        LIBRARY_VERSION,
        &[("ספר", "/משנה", BOOK, 0, lines.join("\n"))],
    );
    let segment =
        otzaria_semantic_search::semantic::oxv::reader::Segment::open(&base.join("segment.oxv"))
            .unwrap();
    let aliases: Vec<_> = segment.occurrences().filter(|row| row.is_alias()).collect();
    assert_eq!(aliases.len(), 1);
    assert_eq!(
        aliases[0].key,
        key(&lines, 2),
        "the short line shares the following neighbour"
    );
    let mut changed = lines.clone();
    words[20] = "משה";
    changed[2] = words.join(" ");
    assert_eq!(
        key(&lines, 1),
        key(&changed, 1),
        "the short line's capped context is unchanged"
    );
    assert_ne!(
        key(&lines, 2),
        key(&changed, 2),
        "the neighbour's own key changed"
    );
    let device = pipeline.root.path().join("device");
    std::fs::create_dir_all(&device).unwrap();
    add_books(
        &mut SearchEngine::new(device.to_str().unwrap()),
        &[("ספר", "/משנה", BOOK, 0, changed.join("\n"))],
    );
    let engine = SearchEngine::new(device.to_str().unwrap());
    let vectors = pipeline.root.path().join("vectors");
    let token = SemanticCancellationToken::new();
    engine
        .install_semantic_vectors(pipeline.install_input(&vectors, &base), &token)
        .unwrap();
    engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir_string(&vectors),
            model_path: dir_string(&pipeline.model_file),
            model_identity_json: serde_json::to_string(&pipeline.model).unwrap(),
            onnx_runtime_path: None,
            scan_threads: None,
        })
        .unwrap();
    let short_under = |alias_penalty: f64| {
        engine
            .search_semantic(
                after.clone(),
                vec![],
                100,
                0,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::SemanticOnly,
                None,
                false,
                false,
                Some(SemanticRankingOptions {
                    alias_penalty,
                    ..SemanticRankingOptions::defaults()
                }),
                &token,
                None,
            )
            .unwrap()
            .results
            .into_iter()
            .find(|hit| {
                hit.file_path == BOOK && hit.segment == 1 && hit.matched_window == ALIAS_WINDOW
            })
    };
    let short = || short_under(SemanticRankingOptions::defaults().alias_penalty);
    // Its neighbour no longer holds the vector, so nothing stands for the short line.
    let found = short().expect("the unchanged short line is found before compaction");
    let unpenalized = short_under(0.0).expect("found without the alias penalty too");
    let penalty = unpenalized.semantic_score.unwrap() - found.semantic_score.unwrap();
    assert!(
        (penalty - SemanticRankingOptions::defaults().alias_penalty as f32).abs() < 1e-3,
        "the alias is scored the alias penalty below its vector's score: {penalty}"
    );
    assert_eq!(
        found.snippet_html, lines[1],
        "an alias has no matched window and is shown as the whole short line"
    );
    let highlighted = engine
        .semantic_passage_highlights(
            lines[1].clone(),
            vec![SemanticHighlightTarget {
                file_path: BOOK.to_string(),
                id: found.id,
                window: ALIAS_WINDOW,
            }],
            &token,
        )
        .unwrap();
    assert!(!highlighted[0].is_highlighted, "{highlighted:?}");
    assert!(
        highlighted[0].snippet_html.is_empty(),
        "a short alias has no partial-window highlight to paint: {highlighted:?}"
    );
    let result = engine
        .compact_semantic_vectors(
            dir_string(&vectors),
            Some(LIBRARY_VERSION),
            Some(SemanticCompactionPolicy {
                force: true,
                ..SemanticCompactionPolicy::defaults()
            }),
            &token,
        )
        .unwrap();
    assert!(result.compacted, "{}", result.reason);
    assert!(
        short().is_some(),
        "compaction must preserve the still-live alias"
    );
    let set = otzaria_semantic_search::semantic::segment_set::SegmentSet::open(&vectors).unwrap();
    let mut records = Vec::new();
    set.book_occurrences(BOOK, &mut records);
    let shared: Vec<_> = records
        .iter()
        .filter(|(target, _)| *target == aliases[0].key)
        .collect();
    assert_eq!(
        shared.len(),
        1,
        "no normal occurrence is invented for the old neighbour"
    );
    assert_eq!(shared[0].1.window, ALIAS_WINDOW);
    assert_eq!(shared[0].1.anchor, Some(aliases[0].anchor));
}

/// The selected compact Pardes family is a live model, not only an offline plan.
/// An unchanged index's persisted column belongs to Meivin and must not be read
/// as a Pardes key; opening the two recipes in one process must not reuse keys.
#[test]
fn pardes_live_search_resolves_its_recipe_and_survives_switching_from_meivin() {
    use search_engine::semantic_keys::pardes_chunking;
    let clause = "דיני מוקצה בשבת נאמרו בכלים ובחפצים שדרכם להשתמש בהם לצורך גופם או מקומם בבית";
    let mut books = default_books();
    books.push(("הלכות", "/הלכה", "/books/pardes-notes.txt", 2,
        format!("פתיחה ארוכה של מקור ובה מילים נוספות על הלכות אחרות שאינן נוגעות לענין. {clause}. סוף המקור עוסק בדיני תפילה וברכות שאינם קשורים לשאלה הזאת")));
    let meivin = build_library_under(&books, false, production_chunking());
    let pardes = build_library_under(&books, false, pardes_chunking());
    let mut engine = meivin.engine();
    engine.open_semantic_artifact(meivin.input()).unwrap();
    let before = semantic_lines(&engine, PROBE_LINE, &[]);
    assert!(before
        .iter()
        .any(|(book, _, ordinal)| book == GENESIS && *ordinal == 3));
    engine.disable_semantic();
    let fresh = pardes.vectors.with_file_name("pardes-api-installed");
    let (segment, manifest, digest) = release(&pardes.package);
    let installed = engine
        .install_semantic_vectors(
            pardes.install_input(&fresh, &segment, &manifest, Some(digest)),
            &SemanticCancellationToken::new(),
        )
        .unwrap();
    assert_eq!(installed.kind, SemanticVectorsPackageKind::Base);
    let mut input = pardes.input();
    input.vectors_dir = dir_string(&fresh);
    let status = engine.open_semantic_artifact(input).unwrap();
    assert!(status.available);
    for facets in [&[][..], &["/מקרא"][..]] {
        let found = semantic_lines(&engine, PROBE_LINE, facets);
        assert!(
            found
                .iter()
                .any(|(book, _, ordinal)| book == GENESIS && *ordinal == 3),
            "Pardes keys must resolve on the Meivin-column index: {found:?}"
        );
    }
    let hit = search(
        &engine,
        clause,
        &["/הלכה"],
        SemanticRetrievalMode::SemanticOnly,
    )
    .results
    .into_iter()
    .find(|hit| hit.file_path == "/books/pardes-notes.txt")
    .expect("Pardes source resolves before highlighting");
    let marked = engine
        .semantic_passage_highlights(
            clause.into(),
            vec![search_engine::api::search_engine::SemanticHighlightTarget {
                file_path: hit.file_path,
                id: hit.id,
                window: hit.matched_window,
            }],
            &SemanticCancellationToken::new(),
        )
        .unwrap();
    assert!(marked[0].is_highlighted);
    assert!(marked[0].snippet_html.contains("<mark>"));
    assert!(!marked[0].snippet_html.contains("query:"));
    assert!(!marked[0].snippet_html.contains("[PASSAGE]"));
    let coverage = engine
        .semantic_coverage(
            fresh.to_string_lossy().into_owned(),
            &SemanticCancellationToken::new(),
        )
        .unwrap();
    assert_eq!(coverage.covered_lines, coverage.live_keyed_lines);
    assert_eq!(coverage.ratio, 1.0);
    engine.disable_semantic();
    engine.open_semantic_artifact(meivin.input()).unwrap();
    assert_eq!(semantic_lines(&engine, PROBE_LINE, &[]), before);
}

/// A second install keeps the first generation as a fallback. Giving it up is refused while
/// the live generation does not open, and once it does, the fallback goes and the open
/// session keeps serving; with none left, nothing changes.
#[test]
fn the_previous_generation_is_retired_once_the_live_one_opens() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let vectors = library.package.with_file_name("fresh");
    let dir = dir_string(&vectors);
    let error = engine
        .retire_previous_semantic_generation(dir.clone())
        .err()
        .expect("nothing installed");
    assert_eq!(
        error.kind,
        SemanticErrorKind::ArtifactMissing,
        "{}",
        error.message
    );
    assert!(!vectors.exists(), "a refusal creates nothing");

    let (segment, manifest, digest) = release(&library.package);
    let input = || library.install_input(&vectors, &segment, &manifest, Some(digest.clone()));
    let first = engine.install_semantic_vectors(input(), &token).unwrap();
    let alone = engine
        .retire_previous_semantic_generation(dir.clone())
        .unwrap();
    assert_eq!(
        (
            alone.generation,
            alone.retired,
            alone.retired_generation,
            alone.bytes_freed
        ),
        (first.generation, false, None, 0)
    );
    let second = engine.install_semantic_vectors(input(), &token).unwrap();
    let previous = vectors.join("PREVIOUS");
    let first_generation = vectors.join(format!("gen-{:06}", first.generation));
    assert!(previous.exists() && first_generation.exists());
    let error = engine
        .retire_previous_opened_semantic_generation(dir.clone(), &token)
        .err()
        .expect("no artifact session is open");
    assert_eq!(error.kind, SemanticErrorKind::NotConfigured);
    assert!(previous.exists());

    // The fallback is all the set serves while the live generation does not open.
    let current = vectors.join("CURRENT");
    let pointer = std::fs::read(&current).unwrap();
    std::fs::write(&current, b"damaged").unwrap();
    let error = engine
        .retire_previous_semantic_generation(dir.clone())
        .err()
        .expect("the live generation does not open");
    assert_eq!(
        error.kind,
        SemanticErrorKind::ArtifactCorrupt,
        "{}",
        error.message
    );
    assert!(previous.exists() && first_generation.exists());
    std::fs::write(&current, pointer).unwrap();

    engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir.clone(),
            ..library.input()
        })
        .unwrap();
    assert!(
        !engine
            .semantic_vectors_info(dir.clone())
            .unwrap()
            .recovered_from_previous
    );
    let continued = |engine: &SearchEngine| {
        search_page(
            engine,
            PROBE_LINE,
            1,
            1,
            SemanticRetrievalMode::SemanticOnly,
            None,
        )
        .session_restarted
    };
    search_page(
        &engine,
        PROBE_LINE,
        1,
        0,
        SemanticRetrievalMode::SemanticOnly,
        None,
    );
    let report = engine
        .retire_previous_opened_semantic_generation(dir.clone(), &token)
        .unwrap();
    assert_eq!(
        (report.generation, report.retired, report.retired_generation),
        (second.generation, true, Some(first.generation))
    );
    assert!(
        !continued(&engine),
        "a session on the live generation keeps its pages"
    );
    assert!(report.bytes_freed > 0);
    assert!(!previous.exists() && !first_generation.exists());
    assert_eq!(engine.semantic_status().state, SemanticState::Ready);
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &[]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 3))
    );
    assert!(
        !engine
            .retire_previous_semantic_generation(dir)
            .unwrap()
            .retired
    );
}

/// A session that opened the fallback, while the live generation did not open, moves onto
/// the live generation when the fallback is retired, and its pages are computed again.
#[test]
fn retiring_the_generation_a_session_serves_moves_it_onto_the_live_one() {
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    let vectors = library.package.with_file_name("fresh");
    let dir = dir_string(&vectors);
    let (segment, manifest, digest) = release(&library.package);
    let input = || library.install_input(&vectors, &segment, &manifest, Some(digest.clone()));
    let first = engine.install_semantic_vectors(input(), &token).unwrap();
    let second = engine.install_semantic_vectors(input(), &token).unwrap();

    let current = vectors.join("CURRENT");
    let pointer = std::fs::read(&current).unwrap();
    std::fs::write(&current, b"damaged").unwrap();
    engine
        .open_semantic_artifact(SemanticArtifactInput {
            vectors_dir: dir.clone(),
            ..library.input()
        })
        .unwrap();
    std::fs::write(&current, pointer).unwrap();
    let report = engine
        .retire_previous_opened_semantic_generation(dir.clone(), &token)
        .unwrap();
    assert_eq!(report.generation, second.generation);
    assert!(!report.retired);
    assert!(vectors.join("PREVIOUS").exists());
    search_page(
        &engine,
        PROBE_LINE,
        1,
        0,
        SemanticRetrievalMode::SemanticOnly,
        None,
    );

    let report = engine.retire_previous_semantic_generation(dir).unwrap();
    assert_eq!(
        (report.generation, report.retired_generation),
        (second.generation, Some(first.generation))
    );
    assert_eq!(engine.semantic_status().state, SemanticState::Ready);
    assert!(
        search_page(
            &engine,
            PROBE_LINE,
            1,
            1,
            SemanticRetrievalMode::SemanticOnly,
            None
        )
        .session_restarted,
        "pages of the retired generation are not continued"
    );
    assert_eq!(
        semantic_lines(&engine, PROBE_LINE, &[]).first(),
        Some(&(GENESIS.to_string(), PROBE_LINE.to_string(), 3))
    );
}

use search_engine::api::search_engine::{
    SemanticLineSpan, SemanticNearestHit, SemanticNearestInput, SemanticNearestResponse,
    SemanticPoint, SemanticPool, MAX_NEAREST_POINTS, MAX_NEAREST_TOP_K, MAX_QUERY_TOKEN_TEXTS,
};

/// The first line of Genesis, which a query repeating it finds first.
const FIRST_LINE: &str = "בראשית ברא אלהים את השמים ואת הארץ";

fn text_point(text: &str) -> SemanticPoint {
    SemanticPoint {
        text: Some(text.to_string()),
        as_passage: false,
        vector: None,
    }
}

fn vector_point(vector: Vec<f32>) -> SemanticPoint {
    SemanticPoint {
        text: None,
        as_passage: false,
        vector: Some(vector),
    }
}

fn nearest_input(points: Vec<SemanticPoint>, pool: SemanticPool) -> SemanticNearestInput {
    SemanticNearestInput {
        points,
        top_k: 10,
        facets: Vec::new(),
        book_paths: None,
        exclude: Vec::new(),
        min_score: None,
        pool,
        max_candidates: 100,
        rescore: false,
    }
}

fn nearest(engine: &SearchEngine, input: SemanticNearestInput) -> SemanticNearestResponse {
    engine
        .semantic_nearest(input, &SemanticCancellationToken::new())
        .unwrap()
}

fn nearest_refusal(engine: &SearchEngine, input: SemanticNearestInput) -> SemanticErrorKind {
    engine
        .semantic_nearest(input, &SemanticCancellationToken::new())
        .expect_err("refused")
        .kind
}

/// (book, ordinal) of each hit, in order.
fn placed(hits: &[SemanticNearestHit]) -> Vec<(String, u64)> {
    hits.iter()
        .map(|hit| (hit.file_path.clone(), hit.segment))
        .collect()
}

/// One text point finds the line a semantic-only search finds first, scored as its own
/// text, with the line's id, place and title read from this index.
#[test]
fn nearest_from_one_text_finds_what_semantic_only_search_finds_first() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    let response = nearest(
        &engine,
        nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best),
    );
    let searched = semantic_lines(&engine, PROBE_LINE, &[]);
    let top = response.hits.first().expect("a hit");
    assert_eq!(
        (top.file_path.as_str(), top.segment),
        (searched[0].0.as_str(), searched[0].2)
    );
    assert_eq!((top.file_path.as_str(), top.segment), (GENESIS, 3));
    assert_eq!(top.title, "בראשית");
    assert_eq!(
        engine.get_document_by_id(top.id).unwrap().unwrap().text,
        PROBE_LINE
    );
    assert!(response
        .hits
        .iter()
        .all(|hit| hit.point == 0 && hit.point_scores.is_empty()));
    assert!(response.per_point.is_empty());
    assert_eq!(response.vectors_library_version, LIBRARY_VERSION);
    assert!(!response.truncated);
    let lines: BTreeSet<(String, u64)> = placed(&response.hits).into_iter().collect();
    assert_eq!(lines.len(), response.hits.len(), "each line once");
    assert!(response
        .hits
        .windows(2)
        .all(|pair| pair[0].score >= pair[1].score));
}

#[test]
fn nearest_limits_exact_book_paths_before_top_k_and_intersects_facets() {
    let books = [
        ("בראשית", "/מקרא", GENESIS, 0, PROBE_LINE.to_string()),
        ("משנה", "/מקרא/משנה", BERACHOT, 1, BERACHOT_TEXT.to_string()),
    ];
    let library = build_library_of(&books, false);
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let mut input = nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best);
    input.top_k = 1;
    input.facets = vec!["/מקרא".to_string()];
    assert_eq!(
        placed(&nearest(&engine, input.clone()).hits),
        [(GENESIS.to_string(), 0)]
    );
    input.book_paths = Some(vec![BERACHOT.to_string(), BERACHOT.to_string()]);
    assert_eq!(
        placed(&nearest(&engine, input.clone()).hits),
        [(BERACHOT.to_string(), 0)]
    );
    input.book_paths = Some(vec![GENESIS.to_string()]);
    input.facets = vec!["/מקרא/משנה".to_string()];
    assert!(nearest(&engine, input.clone()).hits.is_empty());
    input.book_paths = Some(Vec::new());
    assert_eq!(
        nearest_refusal(&engine, input),
        SemanticErrorKind::InvalidInput
    );
}

/// Pooled, each line comes once, for the point it is nearest; rescored, each carries its
/// score for every point, and its own point's is its score.
#[test]
fn pooled_points_keep_each_line_once_and_rescore_it_against_every_point() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    let mut input = nearest_input(
        vec![text_point(PROBE_LINE), text_point(FIRST_LINE)],
        SemanticPool::Best,
    );
    input.rescore = true;
    let response = nearest(&engine, input);
    let find = |segment| {
        response
            .hits
            .iter()
            .find(|hit| hit.file_path == GENESIS && hit.segment == segment)
            .expect("found")
    };
    assert_eq!(find(3).point, 0);
    assert_eq!(find(0).point, 1);
    for hit in &response.hits {
        assert_eq!(hit.point_scores.len(), 2);
        let own = hit.point_scores[hit.point as usize];
        assert!((own - hit.score).abs() < 1e-4, "{hit:?}");
        assert!(hit.point_scores.iter().all(|score| *score <= own + 1e-4));
    }
    assert!(find(3).point_scores[1] < find(3).point_scores[0]);
    let lines: BTreeSet<(String, u64)> = placed(&response.hits).into_iter().collect();
    assert_eq!(lines.len(), response.hits.len(), "each line once");

    // Kept to one vector, the pool keeps the best of them and says so.
    let best = placed(&response.hits)[0].clone();
    let mut input = nearest_input(
        vec![text_point(PROBE_LINE), text_point(FIRST_LINE)],
        SemanticPool::Best,
    );
    input.max_candidates = 1;
    let response = nearest(&engine, input);
    assert!(response.truncated);
    assert_eq!(placed(&response.hits), vec![best]);
}

#[test]
fn pooled_score_includes_points_that_did_not_select_the_vector() {
    use otzaria_semantic_search::semantic::segment_set::SegmentSet;

    let books = [
        ("בראשית", "/מקרא/תורה", GENESIS, 0, PROBE_LINE.to_string()),
        (
            "משנה ברכות",
            "/משנה/זרעים",
            BERACHOT,
            1,
            BERACHOT_TEXT.to_string(),
        ),
    ];
    let library = build_library_of(&books, false);
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let set = SegmentSet::open(&library.vectors).unwrap();
    let vector_for = |book| {
        let slots = set.book_slots(book);
        assert_eq!(slots.len(), 1);
        let mut vector = vec![0.0; set.codec().dim()];
        assert!(set.decode_slot(&slots[0].slot, &mut vector));
        vector
    };
    let (genesis, berachot) = (vector_for(GENESIS), vector_for(BERACHOT));
    let first = genesis
        .iter()
        .zip(&berachot)
        .map(|(&x, &y)| x - 2.0 * y)
        .collect();
    let second = genesis
        .iter()
        .zip(&berachot)
        .map(|(&x, &y)| 0.8 * x + y)
        .collect();
    let mut input = nearest_input(
        vec![vector_point(first), vector_point(second)],
        SemanticPool::PerPoint,
    );
    input.top_k = 1;
    let per_point = nearest(&engine, input.clone()).per_point;
    assert_eq!(per_point[0].hits[0].file_path, GENESIS);
    assert_eq!(per_point[1].hits[0].file_path, BERACHOT);

    input.pool = SemanticPool::Best;
    input.min_score = Some(per_point[0].hits[0].score + 0.05);
    for rescore in [false, true] {
        input.rescore = rescore;
        let hits = nearest(&engine, input.clone()).hits;
        let hit = hits.iter().find(|hit| hit.file_path == GENESIS).unwrap();
        assert_eq!(hit.point, 1, "{hit:?}");
        if rescore {
            assert!((hit.score - hit.point_scores[1]).abs() < 1e-5, "{hit:?}");
            assert!(hit.point_scores[1] > hit.point_scores[0] + 0.05, "{hit:?}");
        } else {
            assert!(hit.point_scores.is_empty());
        }
    }
}

/// Per point, each point has its own list, in the order the points were given.
#[test]
fn per_point_lists_follow_the_points() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    let response = nearest(
        &engine,
        nearest_input(
            vec![text_point(FIRST_LINE), text_point(PROBE_LINE)],
            SemanticPool::PerPoint,
        ),
    );
    assert!(response.hits.is_empty());
    assert_eq!(response.per_point.len(), 2);
    assert_eq!(
        placed(&response.per_point[0].hits)[0],
        (GENESIS.to_string(), 0)
    );
    assert_eq!(
        placed(&response.per_point[1].hits)[0],
        (GENESIS.to_string(), 3)
    );
    for (point, list) in response.per_point.iter().enumerate() {
        assert!(list.hits.iter().all(|hit| hit.point == point as u32));
    }
}

/// Excluded lines, books outside the facets and lines under `min_score` are not returned.
#[test]
fn excluded_lines_other_books_and_low_scores_are_left_out() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    let mut input = nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best);
    input.exclude = vec![SemanticLineSpan {
        file_path: GENESIS.to_string(),
        from_segment: 2,
        to_segment: 3,
    }];
    let lines = placed(&nearest(&engine, input).hits);
    assert!(!lines.is_empty());
    assert!(!lines.contains(&(GENESIS.to_string(), 3)));
    assert!(!lines.contains(&(GENESIS.to_string(), 2)));

    let mut input = nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best);
    input.facets = vec!["/משנה/זרעים".to_string()];
    let hits = nearest(&engine, input).hits;
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|hit| hit.file_path == BERACHOT));

    // Only the line its own text found best scores as high as that.
    let top = nearest(
        &engine,
        nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best),
    )
    .hits[0]
        .score;
    let mut input = nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best);
    input.min_score = Some(top - 1e-4);
    assert_eq!(
        placed(&nearest(&engine, input).hits),
        vec![(GENESIS.to_string(), 3)]
    );
}

/// A text two books hold is one vector, and both its lines are found.
#[test]
fn a_text_in_two_books_is_found_in_both_by_one_point() {
    let mut books = default_books();
    books.push((
        "בראשית, עותק",
        "/מקרא/תורה",
        "/books/genesis-copy.txt",
        2,
        GENESIS_TEXT.to_string(),
    ));
    let library = build_library_of(&books, false);
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();

    let top = nearest(
        &engine,
        nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best),
    )
    .hits[0]
        .score;
    let mut input = nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best);
    input.min_score = Some(top - 1e-4);
    let found: BTreeSet<(String, u64)> =
        placed(&nearest(&engine, input).hits).into_iter().collect();
    assert_eq!(
        found,
        BTreeSet::from([
            (GENESIS.to_string(), 3),
            ("/books/genesis-copy.txt".to_string(), 3)
        ])
    );
}

#[test]
fn nearest_finds_copies_added_after_the_vector_set_with_and_without_facets() {
    let library = build_library();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let copy = "/books/nearest-copy.txt";
    add_books(
        &mut engine,
        &[
            ("עותק", "/עותקים", copy, 2, BERACHOT_TEXT.to_string()),
            (
                "מקור נוסף",
                "/עותקים",
                "/books/genesis-new-facet.txt",
                3,
                GENESIS_TEXT.to_string(),
            ),
        ],
    );
    let mut input = nearest_input(vec![text_point(BERACHOT_TEXT)], SemanticPool::Best);
    input.top_k = 1;
    assert_eq!(
        placed(&nearest(&engine, input.clone()).hits)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([(BERACHOT.to_string(), 0), (copy.to_string(), 0)])
    );
    input.facets = vec!["/עותקים".to_string()];
    assert_eq!(
        placed(&nearest(&engine, input).hits),
        [(copy.to_string(), 0)]
    );
}

/// A vector point is scaled to unit length, so any multiple of it finds the same lines at
/// the same scores; one of another width, all zeros or not finite is refused, and so is a
/// point that is both a text and a vector, or neither. A passage point is embedded too.
#[test]
fn vector_points_are_scaled_and_checked() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    let dim = library.model.embedding_dim as usize;

    let vector: Vec<f32> = (0..dim).map(|i| ((i * 7 % 13) as f32) - 6.0).collect();
    let once = nearest(
        &engine,
        nearest_input(vec![vector_point(vector.clone())], SemanticPool::Best),
    );
    let scaled = nearest(
        &engine,
        nearest_input(
            vec![vector_point(vector.iter().map(|x| x * 7.5).collect())],
            SemanticPool::Best,
        ),
    );
    assert!(!once.hits.is_empty());
    assert_eq!(placed(&once.hits), placed(&scaled.hits));
    for (a, b) in once.hits.iter().zip(&scaled.hits) {
        assert!((a.score - b.score).abs() < 1e-5);
    }
    let axis = |value| {
        let mut vector = vec![0.0; dim];
        vector[0] = value;
        nearest(
            &engine,
            nearest_input(vec![vector_point(vector)], SemanticPool::Best),
        )
    };
    let unit = axis(1.0);
    for magnitude in [f32::MAX, f32::from_bits(1)] {
        let scaled = axis(magnitude);
        assert_eq!(placed(&unit.hits), placed(&scaled.hits));
        for (a, b) in unit.hits.iter().zip(&scaled.hits) {
            assert_eq!(a.score, b.score);
        }
    }

    for bad in [
        vector_point(vec![1.0; dim + 1]),
        vector_point(vec![0.0; dim]),
        vector_point(vec![f32::NAN; dim]),
        SemanticPoint {
            text: Some(PROBE_LINE.to_string()),
            as_passage: false,
            vector: Some(vec![1.0; dim]),
        },
        SemanticPoint {
            text: None,
            as_passage: false,
            vector: None,
        },
    ] {
        assert_eq!(
            nearest_refusal(&engine, nearest_input(vec![bad], SemanticPool::Best)),
            SemanticErrorKind::InvalidInput
        );
    }

    let passage = SemanticPoint {
        text: Some(PROBE_LINE.to_string()),
        as_passage: true,
        vector: None,
    };
    assert!(
        !nearest(&engine, nearest_input(vec![passage], SemanticPool::Best))
            .hits
            .is_empty()
    );
}

/// Limits out of range are refused as invalid input, a search with no set open as not
/// configured, and a cancelled one as cancelled.
#[test]
fn nearest_refuses_what_it_cannot_serve() {
    let library = build_library();
    let engine = library.engine();
    let input = || nearest_input(vec![text_point(PROBE_LINE)], SemanticPool::Best);
    assert_eq!(
        nearest_refusal(&engine, input()),
        SemanticErrorKind::NotConfigured
    );
    engine.open_semantic_artifact(library.input()).unwrap();

    let mut none = input();
    none.points.clear();
    let mut many = input();
    many.points = vec![text_point(PROBE_LINE); MAX_NEAREST_POINTS + 1];
    let mut zero_k = input();
    zero_k.top_k = 0;
    let mut large_k = input();
    large_k.top_k = MAX_NEAREST_TOP_K + 1;
    let mut no_pool = input();
    no_pool.max_candidates = 0;
    for refused in [none, many, zero_k, large_k, no_pool] {
        assert_eq!(
            nearest_refusal(&engine, refused),
            SemanticErrorKind::InvalidInput
        );
    }
    // `max_candidates` is the pool's: a per-point search does not read it.
    let mut per_point = input();
    per_point.pool = SemanticPool::PerPoint;
    per_point.max_candidates = 0;
    assert_eq!(nearest(&engine, per_point).per_point.len(), 1);

    let cancelled = SemanticCancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        engine
            .semantic_nearest(input(), &cancelled)
            .expect_err("cancelled")
            .kind,
        SemanticErrorKind::Cancelled
    );
}

/// Token counts need an open session and a backend with a tokenizer, and take a bounded
/// number of texts.
#[test]
fn query_tokens_are_refused_without_a_session_or_past_the_limit() {
    let library = build_library();
    let engine = library.engine();
    assert_eq!(
        engine
            .semantic_query_tokens(vec![PROBE_LINE.to_string()])
            .expect_err("no session")
            .kind,
        SemanticErrorKind::NotConfigured
    );
    engine.open_semantic_artifact(library.input()).unwrap();
    assert_eq!(
        engine
            .semantic_query_tokens(vec![String::new(); MAX_QUERY_TOKEN_TEXTS + 1])
            .expect_err("too many")
            .kind,
        SemanticErrorKind::InvalidInput
    );
    // The stand-in embeds without a tokenizer, so it has nothing to count with.
    assert!(engine
        .semantic_query_tokens(vec![PROBE_LINE.to_string()])
        .is_err());
}

#[test]
fn semantic_embed_validates_the_entire_input_before_encoding() {
    use search_engine::api::search_engine::{MAX_EMBED_TEXTS, MAX_EMBED_TEXT_LENGTH};
    let library = build_library();
    let engine = library.engine();
    let token = SemanticCancellationToken::new();
    assert_eq!(
        engine
            .semantic_embed(vec![PROBE_LINE.to_string()], false, &token)
            .unwrap_err()
            .kind,
        SemanticErrorKind::NotConfigured
    );
    engine.open_semantic_artifact(library.input()).unwrap();
    for texts in [
        Vec::new(),
        vec![PROBE_LINE.to_string(); MAX_EMBED_TEXTS + 1],
        vec![PROBE_LINE.to_string(), " \t\n".to_string()],
        vec![
            PROBE_LINE.to_string(),
            "א".repeat(MAX_EMBED_TEXT_LENGTH + 1),
        ],
        vec!["😀".repeat(MAX_EMBED_TEXT_LENGTH / 2 + 1)],
    ] {
        for as_passage in [false, true] {
            assert_eq!(
                engine
                    .semantic_embed(texts.clone(), as_passage, &token)
                    .unwrap_err()
                    .kind,
                SemanticErrorKind::InvalidInput
            );
        }
    }
    let at_limit = engine
        .semantic_embed(vec![PROBE_LINE.to_string(); MAX_EMBED_TEXTS], false, &token)
        .unwrap();
    assert_eq!(at_limit.vectors.len(), MAX_EMBED_TEXTS);
    let utf16_limit = engine
        .semantic_embed(
            vec![format!(
                "{}אא",
                "😀".repeat((MAX_EMBED_TEXT_LENGTH - 2) / 2)
            )],
            false,
            &token,
        )
        .unwrap();
    assert_eq!(utf16_limit.vectors.len(), 1);
    token.cancel();
    assert_eq!(
        engine
            .semantic_embed(vec![PROBE_LINE.to_string()], false, &token)
            .unwrap_err()
            .kind,
        SemanticErrorKind::Cancelled
    );
}

#[test]
fn semantic_embed_vectors_round_trip_through_nearest_for_each_role() {
    let library = build_library();
    let engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    for as_passage in [false, true] {
        let batch = engine
            .semantic_embed(
                vec![PROBE_LINE.to_string(), FIRST_LINE.to_string()],
                as_passage,
                &SemanticCancellationToken::new(),
            )
            .unwrap();
        for (text, vector) in [PROBE_LINE, FIRST_LINE].into_iter().zip(batch.vectors) {
            let mut point = text_point(text);
            point.as_passage = as_passage;
            let direct = nearest(&engine, nearest_input(vec![point], SemanticPool::Best));
            let encoded = nearest(
                &engine,
                nearest_input(vec![vector_point(vector)], SemanticPool::Best),
            );
            assert_eq!(placed(&direct.hits), placed(&encoded.hits));
            for (a, b) in direct.hits.iter().zip(encoded.hits) {
                assert!((a.score - b.score).abs() < 1e-5);
            }
        }
    }
}

/// Otzaria/otzaria#7318: a short line alone in its section — a heading followed directly by a
/// sub-heading — is keyed from its own text alone, the same in every book that holds it.
/// Such lines make no book covered, and a search in a book that shares only them with the set
/// finds none of them; a book that copies a passage is still covered and found there, and the
/// set's own book still finds its heading. From the column and without it.
#[test]
fn a_short_line_alone_in_its_section_covers_no_book_and_is_found_only_where_recorded() {
    const CHUMASH: &str = "/books/chumash.txt";
    const PERSONAL: &str = "/books/personal.txt";
    const COPY: &str = "/books/copy.txt";
    const PASSAGE: &str = "וידבר יהוה אל משה במדבר סיני באהל מועד באחד לחדש השני";
    let official = format!(
        "<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>פרק א</h3>\n{PASSAGE}\n\
         <h2>פרשת נשא</h2>\n<h3>פרק ד</h3>\nנשא את ראש בני גרשון גם הם לבית אבתם למשפחתם\n\
         <h2>סימן פז</h2>\n<h3>סעיף א</h3>\nבראשית ברא אלהים את השמים ואת הארץ והארץ היתה תהו"
    );
    let personal = "<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>אות א</h3>\n\
                    השפע הבא מן המקור הראשון טוב יותר מן השפע העובר דרך אמצעי\n\
                    <h2>פרשת נשא</h2>\n<h3>אות ב</h3>\n\
                    ענין אחר לגמרי שאין לו שום וקטור בסט הזה כלל ועיקר\n\
                    <h2>סימן פז</h2>\n<h3>אות ג</h3>\n\
                    עוד קטע ארוך שנכתב בספר האישי בלבד ואין לו העתק בשום מקום";
    let copy = format!("<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>אות א</h3>\n{PASSAGE}");
    for without_column in [false, true] {
        let mut books = default_books();
        books.push(("חומש", "/מקרא/חומש", CHUMASH, 2, official.clone()));
        let library = build_library_of(&books, without_column);
        let mut engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        add_books(
            &mut engine,
            &[
                ("ספר אישי", "/אישי", PERSONAL, 3, personal.to_string()),
                ("העתק", "/העתק", COPY, 4, copy.clone()),
            ],
        );
        let token = SemanticCancellationToken::new();
        let covered = engine
            .semantic_covered_books(dir_string(&library.vectors), &token)
            .unwrap();
        assert_eq!(
            covered.file_paths,
            [BERACHOT, CHUMASH, COPY, GENESIS].map(str::to_string),
            "without column: {without_column}"
        );

        let found = |query: &str, facet: &str| -> Vec<(String, String)> {
            search(
                &engine,
                query,
                &[facet],
                SemanticRetrievalMode::SemanticOnly,
            )
            .results
            .into_iter()
            .map(|hit| (hit.file_path, hit.snippet_html))
            .collect()
        };
        for query in [
            "השפע הבא מן המקור הראשון טוב יותר מן השפע העובר דרך אמצעי",
            "פרשת נשא",
        ] {
            assert_eq!(
                found(query, "/אישי"),
                [],
                "{query}, without column: {without_column}"
            );
        }
        // Without the column a filtered search plans no arrivals, so a copy is found only
        // from the column.
        if !without_column {
            let copied = found(PASSAGE, "/העתק");
            assert!(
                copied
                    .iter()
                    .any(|(path, snippet)| path == COPY && snippet.contains("במדבר סיני")),
                "the copied passage: {copied:?}"
            );
        }
        let own = found("פרשת נשא", "/מקרא/חומש");
        assert!(
            own.iter()
                .any(|(path, snippet)| path == CHUMASH && snippet.contains("פרשת נשא")),
            "the set's own heading, without column: {without_column}: {own:?}"
        );
    }
}

/// Otzaria/otzaria#7318: a blank line after a heading adds nothing to its key, so the heading
/// is still keyed from its own short text alone, and still covers no book.
#[test]
fn a_short_line_with_only_blank_lines_of_its_section_beside_it_covers_no_book() {
    const CHUMASH: &str = "/books/chumash.txt";
    const PERSONAL: &str = "/books/personal.txt";
    let official = "<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>פרק א</h3>\n\
                    וידבר יהוה אל משה במדבר סיני באהל מועד באחד לחדש השני\n\
                    <h2>פרשת נשא</h2>\n<h3>פרק ד</h3>\nנשא את ראש בני גרשון גם הם לבית אבתם למשפחתם";
    let personal = "<h1>חומש במדבר</h1>\n\n<h2>פרשת במדבר</h2>\n\n<h3>אות א</h3>\n\
                    השפע הבא מן המקור הראשון טוב יותר מן השפע העובר דרך אמצעי\n\
                    <h2>פרשת נשא</h2>\n  \n<h3>אות ב</h3>\n\
                    ענין אחר לגמרי שאין לו שום וקטור בסט הזה כלל ועיקר";
    for without_column in [false, true] {
        let mut books = default_books();
        books.push(("חומש", "/מקרא/חומש", CHUMASH, 2, official.to_string()));
        let library = build_library_of(&books, without_column);
        let mut engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        add_books(
            &mut engine,
            &[("ספר אישי", "/אישי", PERSONAL, 3, personal.to_string())],
        );
        let covered = engine
            .semantic_covered_books(
                dir_string(&library.vectors),
                &SemanticCancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            covered.file_paths,
            [BERACHOT, CHUMASH, GENESIS].map(str::to_string),
            "without column: {without_column}"
        );
        let scoped: Vec<(String, String)> = search(
            &engine,
            "פרשת נשא",
            &["/אישי"],
            SemanticRetrievalMode::SemanticOnly,
        )
        .results
        .into_iter()
        .map(|hit| (hit.file_path, hit.snippet_html))
        .collect();
        assert_eq!(scoped, [], "without column: {without_column}");
    }
}

/// Otzaria/otzaria#7318: when the set's own book no longer holds a heading, a search finds the
/// text where it moved to; a short line alone in its section of another book is not where it
/// moved.
#[test]
fn a_short_line_alone_in_its_section_is_not_found_as_moved_text() {
    const CHUMASH: &str = "/books/chumash.txt";
    const PERSONAL: &str = "/books/personal.txt";
    let official = "<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>פרק א</h3>\n\
                    וידבר יהוה אל משה במדבר סיני באהל מועד באחד לחדש השני\n\
                    <h2>פרשת נשא</h2>\n<h3>פרק ד</h3>\nנשא את ראש בני גרשון גם הם לבית אבתם למשפחתם";
    let changed = "<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>פרק א</h3>\n\
                   וידבר יהוה אל משה במדבר סיני באהל מועד באחד לחדש השני\n\
                   <h2>פרשת נשא ובהעלותך</h2>\n<h3>פרק ד</h3>\nנשא את ראש בני גרשון גם הם לבית אבתם למשפחתם";
    let personal = "<h1>ספר אישי</h1>\n<h2>פרשת נשא</h2>\n<h3>אות ב</h3>\n\
                    ענין אחר לגמרי שאין לו שום וקטור בסט הזה כלל ועיקר";
    let mut books = default_books();
    books.push(("חומש", "/מקרא/חומש", CHUMASH, 2, official.to_string()));
    let library = build_library_of(&books, false);
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    add_books(
        &mut engine,
        &[("ספר אישי", "/אישי", PERSONAL, 3, personal.to_string())],
    );
    replace_book(
        &mut engine,
        ("חומש", "/מקרא/חומש", CHUMASH, 2, changed.to_string()),
    );
    let found: Vec<(String, String)> = search(
        &engine,
        "פרשת נשא",
        &[],
        SemanticRetrievalMode::SemanticOnly,
    )
    .results
    .into_iter()
    .map(|hit| (hit.file_path, hit.snippet_html))
    .collect();
    assert!(
        found
            .iter()
            .all(|(path, snippet)| !(path == PERSONAL && snippet.contains("פרשת נשא"))),
        "{found:?}"
    );
}

/// Otzaria/otzaria#7318: what the first search and the coverage cost with thousands of short
/// lines alone in their sections, each in a fresh session. A measurement, not a check:
/// `cargo test --features semantic-mock --test semantic_artifact -- --ignored --nocapture
/// short_lines_alone_timing`.
#[test]
#[ignore]
fn short_lines_alone_timing() {
    const OFFICIAL: &str = "/books/timing_official.txt";
    const HELD: &str = "/books/timing_held.txt";
    const UNHELD: &str = "/books/timing_unheld.txt";
    let n = 3000;
    let mut official = String::from("<h1>ספר רשמי לבדיקה</h1>\n");
    let mut held = String::from("<h1>ספר אישי א</h1>\n");
    let mut unheld = String::from("<h1>ספר אישי ב</h1>\n");
    for i in 0..n {
        official.push_str(&format!(
            "<h2>סימן {i}</h2>\n<h3>סעיף א</h3>\nתוכן רשמי ארוך של הסימן מספר {i} שיש לו וקטור בסט\n"
        ));
        held.push_str(&format!(
            "<h2>סימן {i}</h2>\n<h3>סעיף א</h3>\nתוכן אישי ארוך של הסימן מספר {i} שאין לו וקטור בסט\n"
        ));
        unheld.push_str(&format!(
            "<h2>ענף {i}</h2>\n<h3>פסקה</h3>\nתוכן אישי ארוך של הענף מספר {i} שאין לו וקטור בסט\n"
        ));
    }
    let mut books = default_books();
    books.push(("רשמי", "/מקרא/רשמי", OFFICIAL, 2, official));
    let library = build_library_of(&books, false);
    {
        let mut engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        add_books(
            &mut engine,
            &[
                ("אישי א", "/אישיא", HELD, 3, held),
                ("אישי ב", "/אישיב", UNHELD, 4, unheld),
            ],
        );
    }
    let fresh = || {
        let engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        engine
    };
    let time = |label: &str, engine: &SearchEngine, facets: &[&str]| {
        let started = std::time::Instant::now();
        let found = search(
            engine,
            "סימן 17",
            facets,
            SemanticRetrievalMode::SemanticOnly,
        );
        eprintln!(
            "timing {label}: {:?} ({} results)",
            started.elapsed(),
            found.results.len()
        );
    };
    let covered = |engine: &SearchEngine| {
        let started = std::time::Instant::now();
        let covered = engine
            .semantic_covered_books(
                dir_string(&library.vectors),
                &SemanticCancellationToken::new(),
            )
            .unwrap();
        eprintln!(
            "timing covered books: {:?} {:?}",
            started.elapsed(),
            covered.file_paths
        );
    };
    {
        let engine = fresh();
        covered(&engine);
        covered(&engine);
    }
    {
        let engine = fresh();
        time("unscoped first", &engine, &[]);
        time("unscoped second", &engine, &[]);
    }
    {
        let engine = fresh();
        time("scoped unheld first", &engine, &["/אישיב"]);
        time("scoped unheld second", &engine, &["/אישיב"]);
    }
    {
        let engine = fresh();
        time("scoped held first", &engine, &["/אישיא"]);
        covered(&engine);
        covered(&engine);
    }
}

/// Otzaria/otzaria#7318: a personal book (`uid:`) keeps its text in user_books.db. While that
/// text cannot be read, its headings are taken as "not alone" and the book as covered. Once it
/// can be read again, the same engine must answer as a fresh one does: no answer kept from the
/// time it could not be read, in the coverage or in a search filtered to the book.
///
/// It configures the process-wide personal-books line source, and each change of it restarts
/// every kept search session of the process (`query_cache_generation`): run beside the other
/// tests of this file, it made their continuations restart. So it runs in a process of its own.
#[test]
fn an_answer_from_unreadable_text_is_not_kept_once_the_text_can_be_read() {
    let name = "an_answer_from_unreadable_text_in_a_process_of_its_own";
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", name, "--test-threads=1"])
        .output()
        .unwrap();
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
}

#[test]
#[ignore = "run alone by an_answer_from_unreadable_text_is_not_kept_once_the_text_can_be_read"]
fn an_answer_from_unreadable_text_in_a_process_of_its_own() {
    use search_engine::api::search_engine::configure_user_books_line_source;
    const CHUMASH: &str = "/books/chumash.txt";
    const UID: &str = "uid:1";
    let rows = [
        "<h1>חומש במדבר</h1>",
        "",
        "<h2>פרשת במדבר</h2>",
        "",
        "<h3>אות א</h3>",
        "השפע הבא מן המקור הראשון טוב יותר מן השפע העובר דרך אמצעי",
        "<h2>פרשת נשא</h2>",
        "",
        "<h3>אות ב</h3>",
        "ענין אחר לגמרי שאין לו שום וקטור בסט הזה כלל ועיקר",
    ];
    let official = "<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>פרק א</h3>\n\
                    וידבר יהוה אל משה במדבר סיני באהל מועד באחד לחדש השני\n\
                    <h2>פרשת נשא</h2>\n<h3>פרק ד</h3>\nנשא את ראש בני גרשון גם הם לבית אבתם למשפחתם";
    let db_dir = TempDir::new().unwrap();
    let db = db_dir.path().join("user_books.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE line (id INTEGER PRIMARY KEY AUTOINCREMENT, bookId INTEGER NOT NULL,
                                lineIndex INTEGER NOT NULL, content TEXT NOT NULL, heRef TEXT,
                                tocEntryId INTEGER);
             CREATE INDEX idx_line_book_index ON line(bookId, lineIndex);
             CREATE TABLE zstd_dict (id INTEGER PRIMARY KEY, dict BLOB NOT NULL);",
        )
        .unwrap();
        for (index, row) in rows.iter().enumerate() {
            conn.execute(
                "INSERT INTO line (bookId, lineIndex, content) VALUES (1, ?1, ?2)",
                rusqlite::params![index as i64, row],
            )
            .unwrap();
        }
    }
    let mut books = default_books();
    books.push(("חומש", "/מקרא/חומש", CHUMASH, 2, official.to_string()));
    let library = build_library_of(&books, false);
    let covered = |engine: &SearchEngine| {
        engine
            .semantic_covered_books(
                dir_string(&library.vectors),
                &SemanticCancellationToken::new(),
            )
            .unwrap()
            .file_paths
    };
    let scoped = |engine: &SearchEngine| -> Vec<(String, String)> {
        search(
            engine,
            "פרשת נשא",
            &["/אישי"],
            SemanticRetrievalMode::SemanticOnly,
        )
        .results
        .into_iter()
        .map(|hit| (hit.file_path, hit.snippet_html))
        .collect()
    };
    let db_path = db.to_string_lossy().into_owned();
    // Readable while indexing, so the book keeps its text in the database.
    configure_user_books_line_source(Some(db_path.clone())).unwrap();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    engine
        .add_text_book(
            "ספר אישי".to_string(),
            "/אישי".to_string(),
            UID.to_string(),
            rows.join("\n"),
            None,
            TextStorage::LibraryDb,
            None,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    // Unreadable for a moment (not configured yet, busy, failed): covered, as before the fix.
    configure_user_books_line_source(None).unwrap();
    let while_unreadable = covered(&engine);
    configure_user_books_line_source(Some(db_path)).unwrap();
    let after = (covered(&engine), scoped(&engine));
    let fresh = library.engine();
    fresh.open_semantic_artifact(library.input()).unwrap();
    let expected = (covered(&fresh), scoped(&fresh));
    configure_user_books_line_source(None).unwrap();
    assert!(
        while_unreadable.iter().any(|path| path == UID),
        "{while_unreadable:?}"
    );
    assert_eq!(
        expected,
        (
            [BERACHOT, CHUMASH, GENESIS].map(str::to_string).to_vec(),
            Vec::new()
        )
    );
    assert_eq!(after, expected);
}

/// Otzaria/otzaria#7318: a search made while a personal book's text cannot be read plans with
/// its headings as "not alone", an answer for that call only. Under a legacy anchor-family set
/// with the `chunkKey` column, whose plans do not read text to discover windows, the plan must
/// not be kept: once the text can be read, a filtered and an unfiltered search answer as a fresh
/// engine does, not with the personal book's headings.
#[test]
fn a_plan_made_while_the_text_cannot_be_read_is_not_kept() {
    // It configures the process-wide personal-books line source, so it runs in a process of
    // its own, as an_answer_from_unreadable_text_is_not_kept_once_the_text_can_be_read does.
    let name = "a_plan_made_while_the_text_cannot_be_read_in_a_process_of_its_own";
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", name, "--test-threads=1"])
        .output()
        .unwrap();
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
}

#[test]
#[ignore = "run alone by a_plan_made_while_the_text_cannot_be_read_is_not_kept"]
fn a_plan_made_while_the_text_cannot_be_read_in_a_process_of_its_own() {
    use search_engine::api::search_engine::configure_user_books_line_source;
    const CHUMASH: &str = "/books/chumash.txt";
    const UID: &str = "uid:1";
    let rows = [
        "<h1>חומש במדבר</h1>",
        "",
        "<h2>פרשת במדבר</h2>",
        "",
        "<h3>אות א</h3>",
        "השפע הבא מן המקור הראשון טוב יותר מן השפע העובר דרך אמצעי",
        "<h2>פרשת נשא</h2>",
        "",
        "<h3>אות ב</h3>",
        "ענין אחר לגמרי שאין לו שום וקטור בסט הזה כלל ועיקר",
    ];
    let official = "<h1>חומש במדבר</h1>\n<h2>פרשת במדבר</h2>\n<h3>פרק א</h3>\n\
                    וידבר יהוה אל משה במדבר סיני באהל מועד באחד לחדש השני\n\
                    <h2>פרשת נשא</h2>\n<h3>פרק ד</h3>\nנשא את ראש בני גרשון גם הם לבית אבתם למשפחתם";
    let db_dir = TempDir::new().unwrap();
    let db = db_dir.path().join("user_books.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE line (id INTEGER PRIMARY KEY AUTOINCREMENT, bookId INTEGER NOT NULL,
                                lineIndex INTEGER NOT NULL, content TEXT NOT NULL, heRef TEXT,
                                tocEntryId INTEGER);
             CREATE INDEX idx_line_book_index ON line(bookId, lineIndex);
             CREATE TABLE zstd_dict (id INTEGER PRIMARY KEY, dict BLOB NOT NULL);",
        )
        .unwrap();
        for (index, row) in rows.iter().enumerate() {
            conn.execute(
                "INSERT INTO line (bookId, lineIndex, content) VALUES (1, ?1, ?2)",
                rusqlite::params![index as i64, row],
            )
            .unwrap();
        }
    }
    let mut books = default_books();
    books.push(("חומש", "/מקרא/חומש", CHUMASH, 2, official.to_string()));
    let library = build_library_under(&books, false, production_chunking().anchor());
    // The personal book's hits; a search that fails while the text cannot be read has none.
    let personal = |engine: &SearchEngine, facets: &[&str]| -> Vec<(String, String)> {
        engine
            .search_semantic(
                "פרשת נשא".to_string(),
                facets.iter().map(|facet| facet.to_string()).collect(),
                10,
                0,
                SemanticLexicalMode::Exact,
                0,
                SemanticRetrievalMode::SemanticOnly,
                None,
                false,
                false,
                None,
                &SemanticCancellationToken::new(),
                None,
            )
            .unwrap()
            .results
            .into_iter()
            .filter(|hit| hit.file_path == UID)
            .map(|hit| (hit.file_path, hit.snippet_html))
            .collect()
    };
    let db_path = db.to_string_lossy().into_owned();
    // Readable while indexing, so the book keeps its text in the database.
    configure_user_books_line_source(Some(db_path.clone())).unwrap();
    let mut engine = library.engine();
    engine.open_semantic_artifact(library.input()).unwrap();
    engine
        .add_text_book(
            "ספר אישי".to_string(),
            "/אישי".to_string(),
            UID.to_string(),
            rows.join("\n"),
            None,
            TextStorage::LibraryDb,
            None,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    // Unreadable for a moment (not configured yet, busy, failed): a filtered and an unfiltered
    // search are made, and plan.
    configure_user_books_line_source(None).unwrap();
    personal(&engine, &["/אישי"]);
    personal(&engine, &[]);
    configure_user_books_line_source(Some(db_path)).unwrap();
    let after = (personal(&engine, &["/אישי"]), personal(&engine, &[]));
    let fresh = library.engine();
    fresh.open_semantic_artifact(library.input()).unwrap();
    let expected = (personal(&fresh, &["/אישי"]), personal(&fresh, &[]));
    configure_user_books_line_source(None).unwrap();
    assert_eq!(expected, (Vec::new(), Vec::new()));
    assert_eq!(after, expected);
}

/// Otzaria/otzaria#7318: what the coverage and the first search cost with many small books
/// that share only short lines alone in their sections with the set, as a library of personal
/// books does. A measurement, not a check:
/// `cargo test --features semantic-mock --test semantic_artifact -- --ignored --nocapture
/// many_books_of_short_lines_alone_timing`.
#[test]
#[ignore]
fn many_books_of_short_lines_alone_timing() {
    const OFFICIAL: &str = "/books/timing_official.txt";
    let mut official = String::from("<h1>ספר רשמי לבדיקה</h1>\n");
    for i in 0..200 {
        official.push_str(&format!(
            "<h2>סימן {i}</h2>\n<h3>סעיף א</h3>\nתוכן רשמי ארוך של הסימן מספר {i} שיש לו וקטור בסט\n"
        ));
    }
    let mut books = default_books();
    books.push(("רשמי", "/מקרא/רשמי", OFFICIAL, 2, official));
    let library = build_library_of(&books, false);
    let personal: Vec<Book> = (0..1500u32)
        .map(|book| {
            let path: &'static str =
                Box::leak(format!("/books/timing_personal_{book}.txt").into_boxed_str());
            let mut text = String::from("<h1>ספר אישי</h1>\n");
            for line in 0..4 {
                let heading = (book * 4 + line) % 200;
                text.push_str(&format!(
                    "<h2>סימן {heading}</h2>\n<h3>אות</h3>\nתוכן אישי ארוך מספר {book} {line} שאין לו וקטור בסט\n"
                ));
            }
            ("אישי", "/אישי", path, 10 + book, text)
        })
        .collect();
    {
        let mut engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        add_books(&mut engine, &personal);
    }
    let fresh = || {
        let engine = library.engine();
        engine.open_semantic_artifact(library.input()).unwrap();
        engine
    };
    let engine = fresh();
    for round in ["first", "again"] {
        let started = std::time::Instant::now();
        let covered = engine
            .semantic_covered_books(
                dir_string(&library.vectors),
                &SemanticCancellationToken::new(),
            )
            .unwrap();
        eprintln!(
            "timing covered books {round}: {:?} ({} books)",
            started.elapsed(),
            covered.file_paths.len()
        );
    }
    for (label, facets) in [("unscoped", &[][..]), ("scoped", &["/אישי"][..])] {
        let engine = fresh();
        let started = std::time::Instant::now();
        let found = search(
            &engine,
            "סימן 17",
            facets,
            SemanticRetrievalMode::SemanticOnly,
        );
        eprintln!(
            "timing {label} first: {:?} ({} results)",
            started.elapsed(),
            found.results.len()
        );
    }
}
