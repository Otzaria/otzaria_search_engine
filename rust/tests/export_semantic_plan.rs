//! `export_semantic_plan` over a small library: the sidecar's plan files, byte for byte what
//! its reference planner writes over the same index, from an index held to its `chunkKey`
//! column and from one whose column counts as absent, keyed from its text, alike.

#![cfg(feature = "semantic-integration")]

use otzaria_semantic_search::distribution::plan::{
    plan_from_corpus, HeldVectors, Plan, PlanManifest, PlanRequest, BOOKS_FILE,
    EMBED_MANIFEST_FILE, EMBED_PLAN_FILE, RECORDS_FILE, TOMBSTONES_FILE,
};
use otzaria_semantic_search::semantic::versioning::{ModelIdentity, ModelPackage};
use search_engine::api::search_engine::{
    configure_line_source, BookOrderEntry, SearchEngine, TextStorage,
};
use search_engine::semantic_corpus::TantivyCorpus;
use search_engine::semantic_keys::production_chunking;
use search_engine::semantic_plan::{export_plan, PlanExport};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const LIBRARY_VERSION: u32 = 30;
const RELEASE_TAG: &str = "v30-20261001000000";
const CREATED_AT: &str = "2026-10-01T00:00:00Z";
const REPEATED: &str = "In the beginning the scribe copied every line with care.";

/// Three books: long lines that stand alone, short ones that borrow their neighbours', one
/// too short to embed, and a line repeated inside a book and across two.
fn books() -> Vec<(&'static str, &'static str, u32, String)> {
    vec![
        (
            "Book A",
            "/books/a.txt",
            0,
            format!(
                "<h2>Chapter one</h2>\n{REPEATED}\nA short one\nok\n{REPEATED}\n\
                 The second line of the chapter is long enough to stand alone."
            ),
        ),
        (
            "Book B",
            "/books/b.txt",
            1,
            format!(
                "<h2>Another book</h2>\n{REPEATED}\n\
                 Lines that differ from the first book's lines entirely.\ntiny"
            ),
        ),
        (
            "Book C",
            "/books/c.txt",
            2,
            "Only one line here, but it is long enough to embed.".to_string(),
        ),
    ]
}

fn model() -> ModelIdentity {
    let chunking = production_chunking();
    ModelIdentity {
        family_id: "test-plan@0000000".to_string(),
        tokenizer_checksum: "a".repeat(64),
        embedding_dim: 256,
        pooling: "in-graph".to_string(),
        max_tokens: 256,
        query_max_tokens: None,
        embedding_text_version: chunking.embedding_text_version,
        normalization_version: chunking.normalization_version,
        chunking_identity: chunking.identity(),
        query_packages: vec![
            ModelPackage {
                checksum: "b".repeat(64),
                quantization: "fp32".to_string(),
            },
            ModelPackage {
                checksum: "c".repeat(64),
                quantization: "int8".to_string(),
            },
        ],
    }
}

/// The fixture library's index, its `chunkKey` column counting as absent when
/// `without_column` asks: this engine's schema, and metadata that records no recipe for it.
fn library(dir: &Path, without_column: bool) -> PathBuf {
    let index = dir.join("index");
    std::fs::create_dir_all(&index).unwrap();
    if without_column {
        let probe = TempDir::new().unwrap();
        drop(SearchEngine::new(probe.path().to_str().unwrap()));
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(probe.path().join("meta.json")).unwrap())
                .unwrap();
        let schema: tantivy::schema::Schema =
            serde_json::from_value(meta["schema"].clone()).unwrap();
        tantivy::Index::create_in_dir(&index, schema).unwrap();
        std::fs::write(
            index.join("otzaria_index_meta.json"),
            serde_json::json!({
                "format": "otzaria-search-index",
                "schema_version": 11,
                "engine_version": "0.9.0",
                "tantivy_version": "0.26.2",
                "created_at_unix_seconds": 0
            })
            .to_string(),
        )
        .unwrap();
    }
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    let mut places = Vec::new();
    for (title, path, order, text) in books() {
        places.push(BookOrderEntry {
            file_path: path.to_string(),
            catalogue_order: order,
            generation_order: 0,
        });
        engine
            .add_text_book(
                title.to_string(),
                "/test".to_string(),
                path.to_string(),
                text,
                None,
                TextStorage::InIndex,
                None,
                None,
            )
            .unwrap();
    }
    engine.set_book_order(places).unwrap();
    engine.commit().unwrap();
    index
}

/// `export_semantic_plan` over `index` into `out`, as a build machine runs it, reading the
/// text the index keeps in a library database from `library` when one is given.
fn run_export(
    index: &Path,
    out: &Path,
    model_file: &Path,
    library: Option<&Path>,
) -> std::process::Output {
    let library_version = LIBRARY_VERSION.to_string();
    let mut command = Command::new(env!("CARGO_BIN_EXE_export_semantic_plan"));
    if let Some(library) = library {
        command.args(["--seforim-db", library.to_str().unwrap()]);
    }
    command
        .args([
            "--index",
            index.to_str().unwrap(),
            "--library-version",
            library_version.as_str(),
            "--release-tag",
            RELEASE_TAG,
            "--model",
            model_file.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--created-at",
            CREATED_AT,
        ])
        .output()
        .expect("the binary runs")
}

fn bytes(dir: &Path, name: &str) -> Vec<u8> {
    std::fs::read(dir.join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// The plan opens as the sidecar opens one, and is what its own planner writes over the same
/// index; an index without the column plans to the same files, keyed from its text.
#[test]
fn the_plan_is_the_sidecars_own_from_either_key_source() {
    let dir = TempDir::new().unwrap();
    let model_file = dir.path().join("model.json");
    std::fs::write(&model_file, serde_json::to_vec(&model()).unwrap()).unwrap();
    let mut planned = Vec::new();
    for without_column in [false, true] {
        let root = dir
            .path()
            .join(if without_column { "keyed" } else { "column" });
        let index = library(&root, without_column);
        let out = root.join("plan");
        let output = run_export(&index, &out, &model_file, None);
        assert!(
            output.status.success(),
            "the export failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let plan = Plan::open(&out).expect("the sidecar reads the plan");
        let manifest = &plan.manifest;
        assert_eq!(manifest.library_version, LIBRARY_VERSION);
        assert_eq!(manifest.library_release_tag, RELEASE_TAG);
        assert_eq!(
            plan.books.names(),
            ["/books/a.txt", "/books/b.txt", "/books/c.txt"]
        );
        let documents = 6 + 4 + 1;
        assert_eq!(
            manifest.parity.checked,
            if without_column { 0 } else { documents },
            "an index is held to its column, line by line; without column: {without_column}"
        );
        assert_eq!(manifest.parity.mismatches, 0);
        let counts = manifest.counts;
        assert_eq!(counts.records, plan.records.len());
        assert!(
            counts.unique < counts.records,
            "the repeated line is one key: {counts:?}"
        );
        assert_eq!(counts.to_embed, counts.unique);
        assert_eq!(counts.tombstones, 0);
        let keys: HashSet<[u8; 16]> = plan
            .records
            .iter()
            .map(|record| record.key_bytes())
            .collect();
        assert_eq!(keys.len() as u64, counts.unique);

        // The sidecar's own planner, over the same index read as its corpus.
        let corpus = TantivyCorpus::from_index_path(
            &index,
            None,
            LIBRARY_VERSION,
            RELEASE_TAG,
            production_chunking(),
        )
        .unwrap();
        let reference = root.join("reference");
        let expected = plan_from_corpus(
            &corpus,
            PlanRequest {
                out_dir: reference.clone(),
                model: model(),
                chunking: production_chunking(),
                passage_package: model().query_packages[0].clone(),
                previous: None,
                warehouse: None,
                created_at: CREATED_AT.to_string(),
            },
        )
        .unwrap();
        for name in [
            RECORDS_FILE,
            BOOKS_FILE,
            EMBED_PLAN_FILE,
            EMBED_MANIFEST_FILE,
            TOMBSTONES_FILE,
        ] {
            assert_eq!(
                bytes(&out, name),
                bytes(&reference, name),
                "{name}, without column: {without_column}"
            );
        }
        assert_eq!(expected.counts, counts);
        assert_eq!(expected.identity, manifest.identity);
        planned.push(out);
    }
    for name in [RECORDS_FILE, BOOKS_FILE, EMBED_PLAN_FILE] {
        assert_eq!(
            bytes(&planned[0], name),
            bytes(&planned[1], name),
            "{name}: the column and the text plan alike"
        );
    }
}

/// `books` as a library database holds an official book: book `n + 1` for the `n`th, its
/// lines the rows at line indexes 0 and on.
fn write_library(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE book (id INTEGER PRIMARY KEY NOT NULL, title TEXT NOT NULL);
         CREATE TABLE line (id INTEGER PRIMARY KEY NOT NULL, bookId INTEGER NOT NULL,
                            lineIndex INTEGER NOT NULL, heRef TEXT);
         CREATE INDEX idx_line_book_index ON line(bookId, lineIndex);
         CREATE TABLE line_content (id INTEGER PRIMARY KEY NOT NULL, content TEXT NOT NULL);",
    )
    .unwrap();
    let mut id = 0i64;
    for (book, (title, _, _, text)) in books().into_iter().enumerate() {
        let book = book as i64 + 1;
        conn.execute(
            "INSERT INTO book (id, title) VALUES (?1, ?2)",
            rusqlite::params![book, title],
        )
        .unwrap();
        for (index, row) in text.split('\n').enumerate() {
            id += 1;
            conn.execute(
                "INSERT INTO line (id, bookId, lineIndex) VALUES (?1, ?2, ?3)",
                rusqlite::params![id, book, index as i64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO line_content (id, content) VALUES (?1, ?2)",
                rusqlite::params![id, row],
            )
            .unwrap();
        }
    }
}

/// An index of `books` as the official books of [`write_library`], their text kept as
/// `storage` says.
fn official_library(dir: &Path, storage: TextStorage) -> PathBuf {
    let index = dir.join("index");
    std::fs::create_dir_all(&index).unwrap();
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    let mut places = Vec::new();
    for (book, (title, _, order, text)) in books().into_iter().enumerate() {
        places.push(BookOrderEntry {
            file_path: format!("id:{}", book + 1),
            catalogue_order: order,
            generation_order: 0,
        });
        engine
            .add_text_book(
                title.to_string(),
                "/test".to_string(),
                format!("id:{}", book + 1),
                text,
                None,
                storage,
                None,
                None,
            )
            .unwrap();
    }
    engine.set_book_order(places).unwrap();
    engine.commit().unwrap();
    index
}

/// An index that keeps official books' text in the library database plans, given that
/// database, to the files an index that stored the text plans to; given none, it is refused.
#[test]
fn a_library_index_plans_from_its_database_like_a_stored_one() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("seforim.db");
    write_library(&db);
    configure_line_source(db.to_string_lossy().into_owned()).unwrap();
    let stored = official_library(&dir.path().join("stored"), TextStorage::InIndex);
    let external = official_library(&dir.path().join("external"), TextStorage::LibraryDb);
    let model_file = dir.path().join("model.json");
    std::fs::write(&model_file, serde_json::to_vec(&model()).unwrap()).unwrap();

    let (from_stored, from_db) = (dir.path().join("plan-stored"), dir.path().join("plan-db"));
    assert!(run_export(&stored, &from_stored, &model_file, None)
        .status
        .success());
    let output = run_export(&external, &from_db, &model_file, Some(&db));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in [RECORDS_FILE, BOOKS_FILE, EMBED_PLAN_FILE, TOMBSTONES_FILE] {
        assert_eq!(bytes(&from_stored, name), bytes(&from_db, name), "{name}");
    }

    let output = run_export(&external, &dir.path().join("plan-none"), &model_file, None);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--seforim-db"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// What a warehouse holds stays out of `embed.jsonl`.
struct Holds(HashSet<[u8; 32]>);

impl HeldVectors for Holds {
    fn holds(&self, sha256: &[u8; 32]) -> bool {
        self.0.contains(sha256)
    }
}

/// A text the warehouse has a vector for is not embedded again; a column that does not hold
/// its line's key fails the parity gate, and no reader accepts the plan.
#[test]
fn a_warehouse_vector_is_not_embedded_and_a_column_off_its_text_fails_the_gate() {
    let dir = TempDir::new().unwrap();
    let index = library(dir.path(), false);
    fn request<'a>(
        index: &Path,
        out: PathBuf,
        warehouse: Option<&'a dyn HeldVectors>,
    ) -> PlanExport<'a> {
        PlanExport {
            index_path: index.to_path_buf(),
            out_dir: out,
            library_version: LIBRARY_VERSION,
            library_release_tag: RELEASE_TAG.to_string(),
            model: model(),
            passage_package: model().query_packages[0].clone(),
            previous: None,
            warehouse,
            created_at: CREATED_AT.to_string(),
        }
    }
    let full = export_plan(request(&index, dir.path().join("full"), None)).unwrap();
    let held = Plan::open(&dir.path().join("full"))
        .unwrap()
        .records
        .get(0)
        .sha256;
    let warehouse = Holds(HashSet::from([held]));
    let report = export_plan(request(&index, dir.path().join("rest"), Some(&warehouse))).unwrap();
    let counts = report.manifest.counts;
    assert_eq!(counts.to_embed, full.manifest.counts.to_embed - 1);
    assert_eq!(counts.revived, 1);
    assert_eq!(counts.records, full.manifest.counts.records);
    assert_eq!(report.embed.records, counts.to_embed);

    // A line added past `add_text_book` keeps a `chunkKey` of 0, whatever its text.
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    engine
        .add_document(
            0,
            "Book D",
            "Book D 1",
            "/test",
            "A line added one document at a time, long enough to embed.",
            0,
            false,
            "/books/d.txt",
            Some(0),
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    drop(engine);
    let model_file = dir.path().join("model.json");
    std::fs::write(&model_file, serde_json::to_vec(&model()).unwrap()).unwrap();
    let out = dir.path().join("forged");
    let output = run_export(&index, &out, &model_file, None);
    assert!(
        !output.status.success(),
        "the parity gate must fail the export"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("parity gate"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest: PlanManifest =
        serde_json::from_slice(&bytes(&out, "plan-manifest.json")).unwrap();
    assert_eq!(manifest.parity.mismatches, 1);
    assert!(
        Plan::open(&out).is_err(),
        "no reader accepts a plan that failed its gate"
    );
}

/// One book whose second line is some 2,000 characters long, in an index of its own.
fn long_line_library(dir: &Path) -> PathBuf {
    let index = dir.join("index");
    std::fs::create_dir_all(&index).unwrap();
    let long = (0..300)
        .map(|word| format!("word{word}"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    engine
        .add_text_book(
            "Book L".to_string(),
            "/test".to_string(),
            "/books/l.txt".to_string(),
            format!("{REPEATED}\n{long}\nThe line after the long one, long enough to embed."),
            None,
            TextStorage::InIndex,
            None,
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    index
}

/// The same binary plans either family by the identity it is given: the windows family a
/// record per window of the long line, in `OXVREC2`, and the published one a record per line,
/// in `OXVREC1`, as the sidecar's own planner does; both hold the column to the first window.
#[test]
fn the_family_given_chooses_whether_a_long_line_plans_its_windows() {
    let dir = TempDir::new().unwrap();
    let index = long_line_library(dir.path());
    let mut records = Vec::new();
    for chunking in [production_chunking(), production_chunking().anchor()] {
        let model = ModelIdentity {
            chunking_identity: chunking.identity(),
            ..model()
        };
        let root = dir.path().join(chunking.identity().to_string());
        let model_file = root.join("model.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&model_file, serde_json::to_vec(&model).unwrap()).unwrap();
        let out = root.join("plan");
        let output = run_export(&index, &out, &model_file, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan = Plan::open(&out).unwrap();
        assert_eq!(plan.manifest.parity.checked, 3);
        assert_eq!(plan.manifest.parity.mismatches, 0);
        assert_eq!(
            plan.manifest.identity.model.chunking_identity,
            chunking.identity()
        );
        let windows: Vec<(u32, u8)> = plan
            .records
            .iter()
            .map(|record| (record.ordinal, record.window))
            .collect();
        assert_eq!(plan.records.is_windowed(), chunking.window_chars > 0);
        if plan.records.is_windowed() {
            // Current indexes store one textHash value per book, leaving other text
            // documents sparse. Missing entries must not invalidate the present hash.
            let engine = SearchEngine::new(index.to_str().unwrap());
            let expected = engine
                .get_book_text_fingerprint("/books/l.txt".into())
                .unwrap();
            assert_ne!(expected, 0);
            let hashes = plan.book_source_hashes().unwrap().unwrap();
            assert_eq!(hashes.get("/books/l.txt"), Some(&expected));
        } else {
            assert!(
                plan.book_source_hashes().unwrap().is_none(),
                "legacy family metadata stays unchanged"
            );
        }

        let corpus = TantivyCorpus::from_index_path(
            &index,
            None,
            LIBRARY_VERSION,
            RELEASE_TAG,
            chunking.clone(),
        )
        .unwrap();
        let reference = root.join("reference");
        plan_from_corpus(
            &corpus,
            PlanRequest {
                out_dir: reference.clone(),
                model: model.clone(),
                chunking,
                passage_package: model.query_packages[0].clone(),
                previous: None,
                warehouse: None,
                created_at: CREATED_AT.to_string(),
            },
        )
        .unwrap();
        for name in [RECORDS_FILE, EMBED_PLAN_FILE, EMBED_MANIFEST_FILE] {
            assert_eq!(bytes(&out, name), bytes(&reference, name), "{name}");
        }
        records.push(windows);
    }
    let [windowed, published] = <[_; 2]>::try_from(records).unwrap();
    assert_eq!(published, [(0, 0), (1, 0), (2, 0)]);
    assert!(windowed.len() >= 6, "{windowed:?}");
    assert!(windowed
        .iter()
        .all(|&(ordinal, window)| window == 0 || ordinal == 1));
    assert_eq!(
        windowed
            .iter()
            .filter(|(_, window)| *window == 0)
            .copied()
            .collect::<Vec<_>>(),
        published
    );

    // A family under any other chunking is refused before the index is read.
    let other = ModelIdentity {
        chunking_identity: production_chunking().identity() ^ 1,
        ..model()
    };
    let model_file = dir.path().join("other.json");
    std::fs::write(&model_file, serde_json::to_vec(&other).unwrap()).unwrap();
    let output = run_export(&index, &dir.path().join("other"), &model_file, None);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("chunking_identity"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A new family's keys differ from the still-valid index column. Audit the column
/// under its original recipe, and produce identical Pardes plans with/without it.
#[test]
fn pardes_plan_uses_its_recipe_and_still_rejects_a_corrupt_index_column() {
    use search_engine::semantic_keys::pardes_chunking;
    let dir = TempDir::new().unwrap();
    let mut selected = model();
    let chunking = pardes_chunking();
    assert_eq!(chunking.identity(), 13334152532150206612);
    selected.family_id = "test/PardesQA491".into();
    selected.embedding_dim = 384;
    selected.max_tokens = 512;
    selected.query_max_tokens = Some(128);
    selected.embedding_text_version = 3;
    selected.normalization_version = 2;
    selected.chunking_identity = chunking.identity();
    let model_file = dir.path().join("pardes-model.json");
    std::fs::write(&model_file, serde_json::to_vec(&selected).unwrap()).unwrap();
    let mut plans = Vec::new();
    let mut indexed_with_column = None;
    for without_column in [false, true] {
        let root = dir.path().join(if without_column {
            "no-column"
        } else {
            "column"
        });
        std::fs::create_dir(&root).unwrap();
        let index = library(&root, without_column);
        let out = root.join("plan");
        let output = run_export(&index, &out, &model_file, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan = Plan::open(&out).unwrap();
        assert_eq!(plan.manifest.parity.mismatches, 0);
        assert_eq!(plan.manifest.parity.checked > 0, !without_column);
        let embedding_texts = String::from_utf8(bytes(&out, EMBED_PLAN_FILE)).unwrap();
        assert!(!embedding_texts.contains("[PASSAGE]"));
        assert!(plan.manifest.counts.records > 0);
        plans.push(out);
        if !without_column {
            indexed_with_column = Some(index);
        }
    }
    for name in [
        RECORDS_FILE,
        BOOKS_FILE,
        EMBED_PLAN_FILE,
        EMBED_MANIFEST_FILE,
        TOMBSTONES_FILE,
    ] {
        assert_eq!(bytes(&plans[0], name), bytes(&plans[1], name), "{name}");
    }
    // Still reject a forged zero key; accepting Pardes must not waive G2.
    let index = indexed_with_column.unwrap();
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    engine
        .add_document(
            0,
            "Forged",
            "Forged1",
            "/test",
            "A forged line long enough to require a nonzero chunk key.",
            0,
            false,
            "/books/forged.txt",
            Some(0),
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    drop(engine);
    let out = dir.path().join("forged-pardes");
    let output = run_export(&index, &out, &model_file, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("parity gate"));
    let manifest: PlanManifest =
        serde_json::from_slice(&bytes(&out, "plan-manifest.json")).unwrap();
    assert_eq!(manifest.parity.mismatches, 1);
    assert!(Plan::open(&out).is_err());
}

/// A new family's keys differ from the still-valid index column. Audit the column
/// under its original recipe, and produce identical BEREL plans with/without it.
#[test]
fn berel_qa387_plan_uses_pinned_recipe_and_preserves_original_column_audit() {
    use search_engine::semantic_keys::berel_qa387_chunking;
    let dir = TempDir::new().unwrap();
    let selected: ModelIdentity =
        serde_json::from_str(include_str!("data/berel_qa387_model.json")).unwrap();
    let chunking = berel_qa387_chunking();
    assert_eq!(chunking.identity(), 14986947946731269408);
    assert_eq!(selected.chunking_identity, chunking.identity());
    assert_eq!(selected.embedding_dim, 768);
    assert_eq!(selected.embedding_text_version, 5);
    assert_eq!(selected.normalization_version, 3);
    let model_file = dir.path().join("berel-model.json");
    std::fs::write(&model_file, serde_json::to_vec(&selected).unwrap()).unwrap();
    let mut plans = Vec::new();
    let mut indexed_with_column = None;
    for without_column in [false, true] {
        let root = dir.path().join(if without_column {
            "no-column"
        } else {
            "column"
        });
        std::fs::create_dir(&root).unwrap();
        let index = library(&root, without_column);
        let out = root.join("plan");
        let output = run_export(&index, &out, &model_file, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan = Plan::open(&out).unwrap();
        assert_eq!(plan.manifest.parity.mismatches, 0);
        assert_eq!(plan.manifest.parity.checked > 0, !without_column);
        let embedding_texts = String::from_utf8(bytes(&out, EMBED_PLAN_FILE)).unwrap();
        assert!(!embedding_texts.contains("[PASSAGE]"));
        assert!(plan.manifest.counts.records > 0);
        plans.push(out);
        if !without_column {
            indexed_with_column = Some(index);
        }
    }
    for name in [
        RECORDS_FILE,
        BOOKS_FILE,
        EMBED_PLAN_FILE,
        EMBED_MANIFEST_FILE,
        TOMBSTONES_FILE,
    ] {
        assert_eq!(bytes(&plans[0], name), bytes(&plans[1], name), "{name}");
    }
    // Still reject a forged zero key; accepting BEREL must not waive G2.
    let index = indexed_with_column.unwrap();
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    engine
        .add_document(
            0,
            "Forged",
            "Forged1",
            "/test",
            "A forged line long enough to require a nonzero chunk key.",
            0,
            false,
            "/books/forged.txt",
            Some(0),
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    drop(engine);
    let out = dir.path().join("forged-berel");
    let output = run_export(&index, &out, &model_file, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("parity gate"));
    let manifest: PlanManifest =
        serde_json::from_slice(&bytes(&out, "plan-manifest.json")).unwrap();
    assert_eq!(manifest.parity.mismatches, 1);
    assert!(Plan::open(&out).is_err());
}

/// Daas registration audits old column keys while emitting its distinct norm4 keys.
#[test]
fn daas_p256_plan_uses_pinned_recipe_and_preserves_original_column_audit() {
    use search_engine::semantic_keys::daas_p256_chunking;
    let dir = TempDir::new().unwrap();
    let selected: ModelIdentity =
        serde_json::from_str(include_str!("data/daas_p256_model.json")).unwrap();
    let chunking = daas_p256_chunking();
    assert_eq!(chunking.identity(), 5649720201833056504);
    assert_eq!(selected.chunking_identity, chunking.identity());
    assert_eq!(selected.embedding_dim, 256);
    assert_eq!(selected.embedding_text_version, 3);
    assert_eq!(selected.normalization_version, 4);
    let model_file = dir.path().join("daas-model.json");
    std::fs::write(&model_file, serde_json::to_vec(&selected).unwrap()).unwrap();
    let mut plans = Vec::new();
    let mut indexed_with_column = None;
    for without_column in [false, true] {
        let root = dir.path().join(if without_column {
            "no-column"
        } else {
            "column"
        });
        std::fs::create_dir(&root).unwrap();
        let index = library(&root, without_column);
        let out = root.join("plan");
        let output = run_export(&index, &out, &model_file, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plan = Plan::open(&out).unwrap();
        assert_eq!(plan.manifest.parity.mismatches, 0);
        assert_eq!(plan.manifest.parity.checked > 0, !without_column);
        let embedding_texts = String::from_utf8(bytes(&out, EMBED_PLAN_FILE)).unwrap();
        assert!(!embedding_texts.contains("[PASSAGE]"));
        assert!(plan.manifest.counts.records > 0);
        plans.push(out);
        if !without_column {
            indexed_with_column = Some(index);
        }
    }
    for name in [
        RECORDS_FILE,
        BOOKS_FILE,
        EMBED_PLAN_FILE,
        EMBED_MANIFEST_FILE,
        TOMBSTONES_FILE,
    ] {
        assert_eq!(bytes(&plans[0], name), bytes(&plans[1], name), "{name}");
    }
    // Still reject a forged zero key; accepting Daas must not waive G2.
    let index = indexed_with_column.unwrap();
    let mut engine = SearchEngine::new(index.to_str().unwrap());
    engine
        .add_document(
            0,
            "Forged",
            "Forged1",
            "/test",
            "A forged line long enough to require a nonzero chunk key.",
            0,
            false,
            "/books/forged.txt",
            Some(0),
            None,
        )
        .unwrap();
    engine.commit().unwrap();
    drop(engine);
    let out = dir.path().join("forged-daas");
    let output = run_export(&index, &out, &model_file, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("parity gate"));
    let manifest: PlanManifest =
        serde_json::from_slice(&bytes(&out, "plan-manifest.json")).unwrap();
    assert_eq!(manifest.parity.mismatches, 1);
    assert!(Plan::open(&out).is_err());
}
