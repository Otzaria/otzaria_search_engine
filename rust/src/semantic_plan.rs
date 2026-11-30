//! The plan of a vector build, from the release index: the sidecar's plan files, written
//! through its plan API.
//!
//! The sidecar defines the plan (`otzaria_semantic_search::distribution::plan`) and leaves
//! the planner over the release index to this crate, which has the index: `records.bin`,
//! which line of which book holds which text; `books.json`, the books by key;
//! `embed.jsonl` and its manifest, the texts that still need a vector; `tombstones.bin`,
//! the keys a previous release held and this one does not; and `plan-manifest.json`, which
//! hashes them all. Every file is the sidecar's writer's, so nothing here is a format.
//!
//! The text of a line is what the index stores, chunked under the recipe compiled into this
//! build — with long-line windows, or without them as the `chunkKey` column is written,
//! whichever the family names — so a plan describes the index the application opens. A
//! line's first window is what the column holds; the others are records of their own. An
//! index whose column was written under another recipe has none this build uses, and its
//! keys are only ever computed from that text. A column this build uses is held to the same
//! computation, line by line: the key's first eight bytes for a line the recipe embeds, `0`
//! for one it does not. That is the plan manifest's parity gate, and a plan that fails it
//! is refused by every reader of plans.
//!
//! A PDF's lines are not planned. No vector is built from them: the index keys them `0`,
//! and a device never resolves a hit to one.
//!
//! The text of an official book indexed with `TextStorage::LibraryDb` is read from the
//! library database the line source is configured with (`--seforim-db` in the tools), and
//! must be the text the index was built from: a row that changed since, or a database that
//! cannot be read, stops the plan.

use crate::api::search_engine::{semantic_texts, TextStatus, LINE_TEXT_VERSION};
use crate::semantic_keys::{
    berel_qa387_chunking, daas_p256_chunking, keyed_chunkings, pardes_chunking, production_chunking,
};
use anyhow::{Context, Result};
use otzaria_semantic_search::distribution::ledger::{split, Ledger};
use otzaria_semantic_search::distribution::plan::{
    BookList, EmbedManifest, EmbedPlanWriter, HeldVectors, Parity, PlanManifest, PlanRecord,
    PlanRecords, RecordsWriter, BOOKS_FILE, BOOK_HASHES_FILE, RECORDS_FILE, TOMBSTONES_FILE,
};
use otzaria_semantic_search::semantic::chunk_key::LineRef;
use otzaria_semantic_search::semantic::chunker::{Chunker, ChunkerConfig, EmbeddedWindow};
use otzaria_semantic_search::semantic::official_index::{
    readable_store_for, readable_store_identity,
};
use otzaria_semantic_search::semantic::recipe::{ChunkingAlgorithm, EmbeddingRecipe};
use otzaria_semantic_search::semantic::versioning::{
    IndexVersion, ModelIdentity, ModelPackage, StoreIdentity, TextIdentity,
};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tantivy::columnar::Column;
use tantivy::schema::Value;
use tantivy::{DocAddress, Index, ReloadPolicy, Searcher, TantivyDocument};

/// What [`export_plan`] plans, and against what.
pub struct PlanExport<'a> {
    /// The release index, opened read-only.
    pub index_path: PathBuf,
    pub out_dir: PathBuf,
    /// The library edition the index holds: its `db_version`.
    pub library_version: u32,
    pub library_release_tag: String,
    /// The vector family. Its `chunking_identity` must be registered for offline plans;
    /// this is independent of the unchanged recipe of the index's chunkKey column.
    pub model: ModelIdentity,
    /// The package the passages are embedded with: one of `model.query_packages`.
    pub passage_package: ModelPackage,
    /// The release before this one, to split against.
    pub previous: Option<&'a Ledger>,
    /// The vectors embedded already, whose texts `embed.jsonl` leaves out.
    pub warehouse: Option<&'a dyn HeldVectors>,
    pub created_at: String,
}

/// What [`export_plan`] wrote.
pub struct PlanExportReport {
    pub manifest: PlanManifest,
    pub embed: EmbedManifest,
    /// Whether parity used the stored `chunkKey` column. Candidate recipe parity uses
    /// the runtime's recipe-specific recomputation instead of a legacy column.
    pub column_checked: bool,
    /// Live documents in the index, and the PDF lines among them that were not planned.
    pub documents: u64,
    pub pdf_lines: u64,
}

/// Books read and keyed at once: enough to keep every core busy, few enough that their
/// texts stay small.
const BOOKS_PER_BATCH: usize = 64;

/// Write the plan of the index at `request.index_path` into `request.out_dir`.
///
/// The plan is written even when the parity gate fails, so the counts can be read; the
/// report's `manifest.parity` says so, and the sidecar refuses to read such a plan.
pub fn export_plan(request: PlanExport<'_>) -> Result<PlanExportReport> {
    // The cheap refusals first: nothing below is worth reading six million lines for if
    // the manifest at the end could not be written.
    let chunking = chunking_of(request.model.chunking_identity)?;
    crate::api::search_engine::ensure_semantic_projection(&request.index_path, &chunking)?;
    EmbeddingRecipe::resolve(&chunking, &request.model)?;
    anyhow::ensure!(
        request
            .model
            .query_packages
            .contains(&request.passage_package),
        "the passage package {} is not one of the family's query packages",
        request.passage_package.checksum
    );
    anyhow::ensure!(
        request.library_release_tag.len() <= 64
            && !request.library_release_tag.chars().any(char::is_control),
        "the release tag {:?} is longer than 64 bytes or holds a control character",
        request.library_release_tag
    );
    let identity = IndexVersion {
        text: TextIdentity::with_line_text_version(LINE_TEXT_VERSION),
        model: request.model.clone(),
        store: readable_store_identity(),
    };
    identity.validate_complete()?;

    let (searcher, chunk_key) = open_index(&request.index_path)?;
    let chunk_key = chunk_key.filter(|_| chunking.embedding_text_version != 4);
    let columns = SegmentColumns::of(&searcher, chunk_key.is_some())?;
    let books = books_of(&searcher)?;
    let documents: u64 = books.values().map(|lines| lines.len() as u64).sum();

    let dir = &request.out_dir;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let book_list = BookList::new(books.keys().cloned().collect())?;
    book_list.write(&dir.join(BOOKS_FILE))?;

    let chunker = Chunker::new(chunking.clone())?;
    if matches!(
        chunker.recipe().0,
        ChunkingAlgorithm::AnchoredLineWindows | ChunkingAlgorithm::CompleteAnchoredLineWindows
    ) {
        let text_hashes = searcher
            .segment_readers()
            .iter()
            .map(|reader| reader.fast_fields().u64("textHash"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let hashes: BTreeMap<_, _> = books
            .iter()
            .map(|(name, docs)| {
                let hash = docs.iter().fold(None, |seen, address| {
                    crate::api::search_engine::combine_fingerprint(
                        seen,
                        text_hashes[address.segment_ord as usize].first(address.doc_id),
                    )
                });
                (name, hash.unwrap_or(0))
            })
            .collect();
        std::fs::write(dir.join(BOOK_HASHES_FILE), serde_json::to_vec(&hashes)?)
            .context("writing the plan's source book hashes")?;
    }
    let mut records = match chunker.recipe().0 {
        ChunkingAlgorithm::AnchoredLine => RecordsWriter::create(&dir.join(RECORDS_FILE))?,
        ChunkingAlgorithm::AnchoredLineWindows | ChunkingAlgorithm::CompleteAnchoredLineWindows => {
            RecordsWriter::create_windowed(&dir.join(RECORDS_FILE))?
        }
    };
    let mut embed = EmbedPlanWriter::create(dir, request.warehouse)?;
    let mut parity = Parity::default();
    let mut pdf_lines = 0u64;
    let names: Vec<&String> = books.keys().collect();
    for (batch, chunk) in names.chunks(BOOKS_PER_BATCH).enumerate() {
        let planned = chunk
            .par_iter()
            .map(|name| plan_book(&searcher, &columns, &chunker, &books[*name], None))
            .collect::<Result<Vec<_>>>()?;
        for (offset, lines) in planned.into_iter().enumerate() {
            let book = (batch * BOOKS_PER_BATCH + offset) as u32;
            for (ordinal, line) in lines.into_iter().enumerate() {
                if let Some(column) = line.column {
                    parity.checked += 1;
                    if column != line.expected_column {
                        parity.mismatches += 1;
                    }
                }
                if line.pdf {
                    pdf_lines += 1;
                    continue;
                }
                let Some(first) = line.text else {
                    continue;
                };
                for (window, sha256, text) in
                    std::iter::once((0, first.0, first.1)).chain(line.windows)
                {
                    records.push(PlanRecord {
                        book,
                        ordinal: ordinal as u32,
                        window,
                        short: window == 0 && line.short,
                        sha256,
                    })?;
                    embed.offer(&sha256, &text)?;
                }
            }
        }
        if (batch + 1) % 50 == 0 {
            log::info!(
                "planned {} of {} book(s)",
                (batch + 1) * BOOKS_PER_BATCH,
                names.len()
            );
        }
    }
    let record_count = records.finish()?;
    let to_embed = embed.records();
    let embed = embed.finish(
        &request.model,
        chunking.identity(),
        &request.passage_package,
    )?;
    anyhow::ensure!(
        record_count > 0,
        "the recipe embeds no line of the {} book(s) in the index",
        book_list.len()
    );

    let plan_records = PlanRecords::open(&dir.join(RECORDS_FILE))?;
    let mut counts = split(
        &plan_records,
        &book_list,
        request.previous,
        request.warehouse,
        &dir.join(TOMBSTONES_FILE),
    )?
    .counts;
    counts.to_embed = to_embed;
    let manifest = PlanManifest::write(
        dir,
        identity,
        request.library_version,
        request.library_release_tag,
        request.previous.map(Ledger::as_previous),
        counts,
        parity,
        request.created_at,
    )?;
    Ok(PlanExportReport {
        manifest,
        embed,
        column_checked: chunk_key.is_some(),
        documents,
        pdf_lines,
    })
}

/// How a vector set's records land on a live index: see [`validate`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Validation {
    /// Live lines the recipe embeds.
    pub keyed_lines: u64,
    /// Those whose key the set records in their own book.
    pub covered_lines: u64,
    /// The windows past the first that the set's recipe embeds of the live lines: none for a
    /// set without windows.
    pub keyed_windows: u64,
    /// Those whose key the set records in their line's book.
    pub covered_windows: u64,
    /// Normalized characters in standalone non-PDF source lines. Short lines which
    /// borrow neighbour context are excluded, as their first window spans joined text.
    pub standalone_text_chars: u64,
    /// Standalone source character positions inside emitted window spans. Overlaps count
    /// once and passage prefixes do not count. Duplicate-window suppression can make
    /// this conservative; it is not semantic recall or whole-library text coverage.
    pub windowed_standalone_chars: u64,
    /// Nonempty standalone source lines with no emitted window.
    pub unwindowed_standalone_lines: u64,
    /// Standalone source lines with some, but not all, positions in emitted window spans.
    pub partially_windowed_standalone_lines: u64,
    /// Short lines whose embeddings borrow context, excluded from character coverage.
    pub borrowed_context_lines: u64,
    /// The set's records: in the index's books, and in books the index does not hold.
    pub records: u64,
    /// Records the runtime resolver verifies at their own hint, with their occurrence
    /// metadata (parent anchor and window when present).
    pub at_hint: u64,
    /// Records the runtime resolver re-anchors to another line of their book.
    pub moved: u64,
    /// Records whose key their book holds nowhere any more, or whose book the index does not
    /// hold at all.
    pub gone: u64,
    /// Books the set records texts in that the index does not hold.
    pub books_missing: u64,
    /// Whether the index has a `chunkKey` column this build uses, which is what a device
    /// resolves records by, and so whether it was held to the lines' text.
    pub column_checked: bool,
    /// Lines whose `chunkKey` column is not their text's key's first 64 bits, `0` for a line
    /// the recipe does not embed: a device would not resolve a record to them, or would find
    /// another text under their key.
    pub column_mismatches: u64,
}

/// How the set's records land on the index at `index_path`, read-only: every book's lines
/// keyed from their text, as [`export_plan`] keys them under the set's chunking, every window
/// of a line included, against the exact source occurrences the runtime resolver reaches
/// from the installed set's occurrence metadata. The audit shares runtime matching and
/// re-anchoring, without the results page's per-hit display limit. It also counts the
/// records of books the index does not hold; and, with the
/// `chunkKey` column, every line's column against its text's key. A set built from this
/// index has every record at its hint, covers every keyed line and names no missing book,
/// and an index built by this build has no column mismatch.
pub fn validate(
    index_path: &Path,
    set: &otzaria_semantic_search::semantic::segment_set::SegmentSet,
) -> Result<Validation> {
    use crate::semantic_resolver::{LiveResolver, ResolverCache};
    use otzaria_semantic_search::cancellation::CancellationToken;
    use otzaria_semantic_search::semantic::oxv::reader::Segment;
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    let (searcher, chunk_key) = open_index(index_path)?;
    let chunking = chunking_of(set.identity().model.chunking_identity)?;
    crate::api::search_engine::ensure_semantic_projection(index_path, &chunking)?;
    let chunk_key = chunk_key.filter(|_| chunking.embedding_text_version != 4);
    let columns = SegmentColumns::of(&searcher, chunk_key.is_some())?;
    let books = books_of(&searcher)?;
    // The column belongs to the production recipe, never to another family's keys.
    // It remains independently audited by plan_book below. For a different recipe,
    // audit_records resolves using the complete keys recomputed from the actual text.
    let resolver_chunk_key =
        if chunking.anchor().identity() == production_chunking().anchor().identity() {
            chunk_key
        } else {
            None
        };
    let standalone_min_chars = chunking.min_meaningful_chars;
    let chunker = Chunker::new(chunking.clone())?;
    let names: Vec<&String> = books.keys().collect();
    // The set holds this many bytes of a key, and is audited at that width.
    let key_len = otzaria_semantic_search::semantic::oxv::format::key_len(
        set.identity().store.store_format_version,
    );
    let cache = Mutex::new(ResolverCache::default());
    let resolver =
        LiveResolver::for_chunking(searcher.clone(), resolver_chunk_key, &cache, chunking)?;
    let cancel = CancellationToken::new();
    let mut validation = Validation {
        column_checked: chunk_key.is_some(),
        ..Validation::default()
    };
    let mut records = Vec::new();
    for chunk in names.chunks(BOOKS_PER_BATCH) {
        let keyed = chunk
            .par_iter()
            .map(|name| {
                let mut mismatches = 0u64;
                let mut text_coverage = TextSpanCoverage::default();
                let mut unwindowed_standalone_lines = 0u64;
                let mut partially_windowed_standalone_lines = 0u64;
                let key = |sha256: &[u8; 32]| {
                    let mut key = [0u8; 16];
                    key[..key_len].copy_from_slice(&sha256[..key_len]);
                    key
                };
                let keys = plan_book(
                    &searcher,
                    &columns,
                    &chunker,
                    &books[*name],
                    Some(standalone_min_chars),
                )?
                .into_iter()
                .map(|line| {
                    text_coverage.source += line.coverage.source;
                    text_coverage.windowed += line.coverage.windowed;
                    text_coverage.borrowed_context_lines += line.coverage.borrowed_context_lines;
                    unwindowed_standalone_lines +=
                        u64::from(line.coverage.source > 0 && line.coverage.windowed == 0);
                    partially_windowed_standalone_lines += u64::from(
                        line.coverage.windowed > 0 && line.coverage.windowed < line.coverage.source,
                    );
                    if let Some(column) = line.column {
                        mismatches += u64::from(column != line.expected_column);
                    }
                    match &line.text {
                        Some((sha256, _)) if !line.pdf => std::iter::once((0, key(sha256)))
                            .chain(
                                line.windows
                                    .iter()
                                    .map(|(window, sha256, _)| (*window, key(sha256))),
                            )
                            .collect(),
                        _ => Vec::new(),
                    }
                })
                .collect::<Vec<Vec<(u8, [u8; 16])>>>();
                Ok((
                    keys,
                    mismatches,
                    text_coverage,
                    unwindowed_standalone_lines,
                    partially_windowed_standalone_lines,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        for (
            name,
            (
                keys,
                mismatches,
                text_coverage,
                unwindowed_standalone_lines,
                partially_windowed_standalone_lines,
            ),
        ) in chunk.iter().zip(keyed)
        {
            validation.column_mismatches += mismatches;
            validation.standalone_text_chars += text_coverage.source;
            validation.windowed_standalone_chars += text_coverage.windowed;
            validation.borrowed_context_lines += text_coverage.borrowed_context_lines;
            validation.unwindowed_standalone_lines += unwindowed_standalone_lines;
            validation.partially_windowed_standalone_lines += partially_windowed_standalone_lines;
            set.book_occurrences(name, &mut records);
            let audit = resolver.audit_records(name, &records, &keys, &cancel)?;
            anyhow::ensure!(
                audit.records.len() == records.len(),
                "the resolver audit returned a different number of records"
            );
            for (ordinal, line) in keys.iter().enumerate() {
                for &(window, key) in line {
                    let covered = u64::from(audit.reached.contains(&(ordinal as u32, window, key)));
                    if window == 0 {
                        validation.keyed_lines += 1;
                        validation.covered_lines += covered;
                    } else {
                        validation.keyed_windows += 1;
                        validation.covered_windows += covered;
                    }
                }
            }
            for record in audit.records {
                validation.records += 1;
                if record.at_hint {
                    validation.at_hint += 1;
                } else if record.resolved {
                    validation.moved += 1;
                } else {
                    validation.gone += 1;
                }
            }
        }
    }

    // The books the set records texts in, from its segments' book tables: those the index
    // does not hold resolve nowhere.
    let mut set_books = BTreeSet::new();
    for segment in &set.info().segments {
        let path = set
            .dir()
            .join("segments")
            .join(format!("{}.oxv", segment.id));
        let opened = Segment::open(&path).with_context(|| format!("opening {}", path.display()))?;
        set_books.extend(opened.books().iter().map(|book| book.name.to_string()));
    }
    for name in set_books.iter().filter(|name| !books.contains_key(*name)) {
        set.book_occurrences(name, &mut records);
        if !records.is_empty() {
            validation.books_missing += 1;
            validation.records += records.len() as u64;
            validation.gone += records.len() as u64;
        }
    }
    Ok(validation)
}

/// What a vector set that declares the store `declared` must declare to be opened by this
/// build with `model`: the line recipe this build indexes with, the model, and that store
/// when this build reads it (`readable_store_for`) — what `open_semantic_artifact` holds a
/// set to, with the one package it loaded among `model`'s query packages.
pub fn installation_identity(model: ModelIdentity, declared: &StoreIdentity) -> IndexVersion {
    IndexVersion {
        text: TextIdentity::with_line_text_version(LINE_TEXT_VERSION),
        model,
        store: readable_store_for(declared),
    }
}

/// The most queries [`sample_queries`] draws: far more than a measurement of recall needs,
/// few enough that a mistyped count is refused rather than allocated for.
pub const MAX_SAMPLED_QUERIES: usize = 100_000;

/// `count` queries drawn from the index at `index_path`, the same ones whenever the index is
/// the same: spans of three to ten consecutive words of its lines, PDF pages aside, at lines
/// chosen with a fixed seed over every book's lines in order. What `validate_semantic_vectors`
/// measures retrieval with when it is handed no queries; fewer only for an index with fewer
/// lines of three words than the draw finds.
pub fn sample_queries(index_path: &Path, count: usize) -> Result<Vec<String>> {
    anyhow::ensure!(
        (1..=MAX_SAMPLED_QUERIES).contains(&count),
        "{count} queries cannot be drawn: the count is from 1 to {MAX_SAMPLED_QUERIES}"
    );
    let (searcher, _) = open_index(index_path)?;
    let books = books_of(&searcher)?;
    let lines: Vec<DocAddress> = books.into_values().flatten().collect();
    anyhow::ensure!(
        !lines.is_empty(),
        "the index at {} holds no line",
        index_path.display()
    );
    let schema = searcher.schema();
    let is_pdf_field = schema.get_field("isPdf")?;
    let mut state: u64 = 0x005E_ED0F_0E1A_7CA5;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // Never for more than the most a count may be, whatever reaches here.
    let mut queries = Vec::with_capacity(count.min(MAX_SAMPLED_QUERIES));
    let mut draws = 0usize;
    while queries.len() < count && draws < count.saturating_mul(50).max(50) {
        draws += 1;
        let address = lines[(next() % lines.len() as u64) as usize];
        let document: TantivyDocument = crate::doc_store::load_document(&searcher, address)
            .with_context(|| format!("reading the document at {address:?}"))?;
        if document
            .get_first(is_pdf_field)
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let text = indexed_lines(&searcher, vec![(address, document)])?
            .pop()
            .expect("one text for one document");
        let words: Vec<&str> = text.split_whitespace().collect();
        if words.len() < 3 {
            continue;
        }
        let len = (3 + (next() % 8) as usize).min(words.len());
        let start = (next() % (words.len() - len + 1) as u64) as usize;
        queries.push(words[start..start + len].join(" "));
    }
    Ok(queries)
}

/// The index at `index_path`, read-only, and its `chunkKey` column when this build uses it.
fn open_index(index_path: &Path) -> Result<(Searcher, Option<tantivy::schema::Field>)> {
    let compatibility =
        crate::api::search_engine::check_index_compatibility(index_path.display().to_string());
    crate::semantic_corpus::ensure_compatible(&compatibility)?;
    // `open_in_dir`, never `open_or_create`, and no writer: a path that holds no index is
    // an error, and nothing here writes.
    let index = Index::open_in_dir(index_path)
        .with_context(|| format!("opening the index at {}", index_path.display()))?;
    let searcher = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .with_context(|| format!("reading the index at {}", index_path.display()))?
        .searcher();
    let chunk_key = crate::api::search_engine::live_chunk_key_field(searcher.schema(), index_path);
    Ok((searcher, chunk_key))
}

/// What one line of a book plans to.
struct PlannedLine {
    /// The SHA-256 of the text the recipe embeds for it, and the text; `None` when it
    /// embeds none. Its first window: what the `chunkKey` column holds.
    text: Option<([u8; 32], String)>,
    /// Each window past the first the recipe embeds for it: its ordinal, SHA-256 and text.
    windows: Vec<(u8, [u8; 32], String)>,
    /// Embedded with its neighbours' context (`Chunker::borrows_context`): a plan's short
    /// record, which may share a neighbour's vector.
    short: bool,
    pdf: bool,
    /// The `chunkKey` column's value, when the index has a column this build uses.
    column: Option<u64>,
    /// Expected value under the index column's original recipe, not the vector family's.
    expected_column: u64,
    coverage: TextSpanCoverage,
}

#[derive(Default)]
struct TextSpanCoverage {
    source: u64,
    windowed: u64,
    borrowed_context_lines: u64,
}

/// Count source positions rather than summed window lengths: overlapping spans count once,
/// passage prefixes and borrowed neighbour context do not count as additional source text.
fn text_span_coverage(
    chunker: &Chunker,
    text: &str,
    windows: &[EmbeddedWindow],
    standalone_min_chars: usize,
) -> TextSpanCoverage {
    let text = text.trim();
    if text.chars().count() < standalone_min_chars {
        return TextSpanCoverage {
            borrowed_context_lines: u64::from(!windows.is_empty()),
            ..TextSpanCoverage::default()
        };
    }
    let normalization = chunker.recipe().2;
    let source = normalization.apply(text).chars().count() as u64;
    let mut spans: Vec<_> = windows.iter().map(|window| window.chars.clone()).collect();
    spans.sort_unstable_by_key(|span| span.start);
    let mut merged: Vec<std::ops::Range<u32>> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(previous) = merged.last_mut() {
            if span.start <= previous.end {
                previous.end = previous.end.max(span.end);
                continue;
            }
        }
        merged.push(span);
    }
    let windowed = merged
        .into_iter()
        .map(|span| {
            let piece: String = text
                .chars()
                .skip(span.start as usize)
                .take((span.end - span.start) as usize)
                .collect();
            normalization.apply(&piece).trim().chars().count() as u64
        })
        .sum::<u64>()
        .min(source);
    TextSpanCoverage {
        source,
        windowed,
        borrowed_context_lines: 0,
    }
}

/// The `chunkKey` column value of a text whose SHA-256 is `sha256`: the key's first eight
/// bytes, big-endian.
fn column_value(sha256: &[u8; 32]) -> u64 {
    u64::from_be_bytes(sha256[..8].try_into().expect("8 of 32"))
}

/// The columns a book's lines are read from, per segment.
struct SegmentColumns {
    section: Vec<crate::derived_columns::SectionIdColumn>,
    chunk_key: Vec<Option<Column<u64>>>,
}

impl SegmentColumns {
    fn of(searcher: &Searcher, chunk_key: bool) -> Result<Self> {
        let mut section = Vec::new();
        let mut keys = Vec::new();
        for reader in searcher.segment_readers() {
            section.push(crate::derived_columns::SectionIdColumn::open(reader)?);
            keys.push(if chunk_key {
                Some(reader.fast_fields().u64("chunkKey")?)
            } else {
                None
            });
        }
        Ok(Self {
            section,
            chunk_key: keys,
        })
    }
}

/// Every live document, by book, in line order: ascending `id`, which `add_text_book`
/// composes from the line's position in its book.
fn books_of(searcher: &Searcher) -> Result<BTreeMap<String, Vec<DocAddress>>> {
    let mut books: BTreeMap<String, Vec<(u64, DocAddress)>> = BTreeMap::new();
    let mut scanned = 0u64;
    let mut name = String::new();
    for (segment_ord, reader) in searcher.segment_readers().iter().enumerate() {
        let ids = reader.fast_fields().u64("id")?;
        let paths = reader
            .fast_fields()
            .str("filePath")?
            .context("the index has no filePath column")?;
        for doc in reader.doc_ids_alive() {
            scanned += 1;
            let id = ids
                .first(doc)
                .with_context(|| format!("document {doc} of segment {segment_ord} has no id"))?;
            let ord = paths.term_ords(doc).next().with_context(|| {
                format!("document {doc} of segment {segment_ord} has no filePath")
            })?;
            name.clear();
            paths.ord_to_str(ord, &mut name)?;
            books
                .entry(name.clone())
                .or_default()
                .push((id, DocAddress::new(segment_ord as u32, doc)));
        }
    }
    anyhow::ensure!(
        scanned == searcher.num_docs(),
        "the scan found {scanned} live document(s), and the index holds {}",
        searcher.num_docs()
    );
    Ok(books
        .into_iter()
        .map(|(name, mut lines)| {
            lines.sort_unstable_by_key(|(id, _)| *id);
            (
                name,
                lines.into_iter().map(|(_, address)| address).collect(),
            )
        })
        .collect())
}

/// One book's lines, read from the index and planned under `chunker`.
fn plan_book(
    searcher: &Searcher,
    columns: &SegmentColumns,
    chunker: &Chunker,
    book: &[DocAddress],
    standalone_min_chars: Option<usize>,
) -> Result<Vec<PlannedLine>> {
    let schema = searcher.schema();
    let is_pdf_field = schema.get_field("isPdf")?;
    let mut documents = Vec::with_capacity(book.len());
    let mut sections = Vec::with_capacity(book.len());
    let mut pdf = Vec::with_capacity(book.len());
    let mut stored_keys = Vec::with_capacity(book.len());
    for &address in book {
        let document: TantivyDocument = crate::doc_store::load_document(searcher, address)
            .with_context(|| format!("reading the document at {address:?}"))?;
        pdf.push(
            document
                .get_first(is_pdf_field)
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        );
        documents.push((address, document));
        let segment = address.segment_ord as usize;
        sections.push(
            columns.section[segment]
                .first(address.doc_id)
                .with_context(|| format!("the document at {address:?} has no sectionId"))?,
        );
        stored_keys.push(
            columns.chunk_key[segment]
                .as_ref()
                .map(|column| column.first(address.doc_id).unwrap_or(0)),
        );
    }
    let separated = chunker.recipe().1
        == otzaria_semantic_search::semantic::recipe::EmbeddingTextRecipe::RolePrefixedMainAndNotes;
    if separated {
        let expected = crate::semantic_keys::recompute_chunk_keys_for(
            searcher,
            book,
            0..book.len(),
            &crate::semantic_keys::next_production_chunking(),
        )?;
        stored_keys = expected
            .into_iter()
            .map(|key| Some(key.map_or(0, |key| key.column_value())))
            .collect();
    }
    let semantic = semantic_texts(searcher, &documents, separated)?;
    for (line, (address, _)) in semantic.iter().zip(&documents) {
        match line.status {
            TextStatus::Ok => {},
            TextStatus::Stale => anyhow::bail!("the library database no longer holds the text the document at {address:?} was indexed from; plan from the database the index was made with"),
            TextStatus::Unavailable => anyhow::bail!("the document at {address:?} keeps its text in the library database, which cannot be read (pass --seforim-db)"),
        }
    }
    let texts: Vec<String> = semantic.iter().map(|line| line.text.clone()).collect();
    let lines: Vec<LineRef<'_>> = texts
        .iter()
        .zip(&sections)
        .map(|(text, &section)| LineRef { text, section })
        .collect();
    // live_chunk_key_field accepts only the unchanged production column recipe.
    // A new vector recipe must still audit that column against its ORIGINAL text,
    // while producing independent embedding texts/keys for the selected family.
    let column_chunker = Chunker::new(production_chunking())?;
    let same_column_text = chunker.recipe().1 == column_chunker.recipe().1
        && chunker.recipe().2 == column_chunker.recipe().2;
    for index in 0..book.len() {
        if !pdf[index] {
            chunker.validate_line_coverage(&lines, index, &semantic[index].semantic_notes)?;
        }
    }
    Ok((0..book.len())
        .map(|index| {
            let embedded = if pdf[index] {
                Vec::new()
            } else {
                chunker.embedded_windows_with_notes(&lines, index, &semantic[index].semantic_notes)
            };
            let coverage = match standalone_min_chars.filter(|_| !pdf[index]) {
                Some(min_chars) => {
                    let main_windows = chunker.embedded_windows(&lines, index);
                    text_span_coverage(chunker, &texts[index], &main_windows, min_chars)
                }
                None => TextSpanCoverage::default(),
            };
            let mut windows = embedded.into_iter().map(|window| {
                let sha256: [u8; 32] = Sha256::digest(window.text.as_bytes()).into();
                (window.ordinal, sha256, window.text)
            });
            let text = windows.next().map(|(_, sha256, text)| (sha256, text));
            let expected_column = if stored_keys[index].is_none() || pdf[index] {
                0
            } else if separated || same_column_text {
                text.as_ref().map_or(0, |(sha256, _)| column_value(sha256))
            } else {
                column_chunker
                    .embedded_text(&lines, index)
                    .map_or(0, |text| {
                        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
                        column_value(&digest)
                    })
            };
            PlannedLine {
                expected_column,
                short: text.is_some() && chunker.borrows_context(&texts[index]),
                text,
                windows: windows.collect(),
                pdf: pdf[index],
                column: stored_keys[index],
                coverage,
            }
        })
        .collect())
}

/// The one of this build's chunkings whose identity a family declares.
fn chunking_of(identity: u64) -> Result<ChunkerConfig> {
    // Offline plan/validation support is separate from live-device resolution support.
    // The old index column is audited under its own recipe in plan_book.
    let pardes = pardes_chunking();
    let supported: Vec<ChunkerConfig> = keyed_chunkings()
        .into_iter()
        .chain([
            pardes.anchor(),
            berel_qa387_chunking(),
            daas_p256_chunking(),
        ])
        .collect();
    supported
        .iter()
        .find(|chunking| chunking.identity() == identity)
        .cloned()
        .with_context(|| {
            let keyed: Vec<String> = supported
                .iter()
                .map(|chunking| chunking.identity().to_string())
                .collect();
            format!(
                "the model's chunking_identity is {identity}, and this build keys lines under \
             chunking {}",
                keyed.join(" or ")
            )
        })
}

/// The text each document was indexed from, exactly: a plan keys the index as it was built,
/// so a library row that changed since, or one that cannot be read, is refused.
fn indexed_lines(
    searcher: &Searcher,
    documents: Vec<(DocAddress, TantivyDocument)>,
) -> Result<Vec<String>> {
    semantic_texts(searcher, &documents, false)?
        .into_iter()
        .zip(&documents)
        .map(|(line, (address, _))| match line.status {
            TextStatus::Ok => Ok(line.text),
            TextStatus::Stale => anyhow::bail!(
                "the library database no longer holds the text the document at {address:?} \
                 was indexed from; plan from the database the index was made with"
            ),
            TextStatus::Unavailable => anyhow::bail!(
                "the document at {address:?} keeps its text in the library database, which \
                 cannot be read (pass --seforim-db)"
            ),
        })
        .collect()
}

/// Now, as a manifest records it: `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_timestamp() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);

    // Howard Hinnant's civil_from_days: exact over the proleptic Gregorian calendar.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_position + 2) / 5 + 1) as u32;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}
