//! The chunk key the index stores for each line, and the recipe it is computed under.
//!
//! A semantic vector is stored under the key of the text it was embedded from — the
//! sidecar's [`ChunkKey`](otzaria_semantic_search::semantic::chunk_key::ChunkKey) — and
//! never under a position, so a line keeps its vector across a library update for as long
//! as the text the recipe builds for it is unchanged. The index records that key for every
//! line in its `chunkKey` column, computed as the line is indexed, which is what ties a
//! vector to the lines that hold its text today without recomputing anything.
//!
//! The key is a function of three things, and an index's metadata records all three beside
//! the column ([`ChunkKeyRecipe`]): the line recipe that turned the book into the text the
//! index stores ([`LINE_TEXT_VERSION`]), the key function
//! ([`KEY_VERSION`]), and the chunking a line's first window is built with
//! ([`production_chunking`]'s anchor). A column written under any other recipe counts as absent.
//!
//! Where an index has no column this build uses, the key of a line is computed again from
//! what the index stores, by [`recompute_chunk_key`]; and that is also how a result is checked
//! against the vector it came from before it is shown.
//!
//! A line whose text is in the library database (`TextStorage::LibraryDb`) is keyed from its
//! row, read back as a result reads it: a row changed since it was indexed is keyed as it
//! reads now, which is the text a result shows, and one that cannot be read now fails the
//! recomputation rather than keying an empty line.
//!
//! At the crate root, not under `api`, so flutter_rust_bridge generates no bindings for it.
//! Compiled into every build, as the sidecar is: the release index is built by one build and
//! opened by all of them. Public on the Rust side alone, for the tools and tests that hold
//! the recipe to the one a model publishes.

#[cfg(feature = "semantic-integration")]
use crate::api::search_engine::line_dedup_hashes;
use crate::api::search_engine::{semantic_texts, TextStatus, LINE_TEXT_VERSION};
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use otzaria_semantic_search::semantic::chunk_key::{ChunkKey, LineRef, KEY_VERSION};
use otzaria_semantic_search::semantic::chunker::{Chunker, ChunkerConfig};
use rayon::prelude::*;
#[cfg(feature = "semantic-integration")]
use std::collections::HashMap;
use tantivy::schema::Value;
use tantivy::{DocAddress, Searcher, TantivyDocument};

/// The chunking the library's vectors are built with: Meivin Round 2's with long-line
/// windows, the sidecar's `config/models/meivin-round2-windows-onnx/chunking.json`.
///
/// Compiled in, because indexing runs with no model configured: every build computes a
/// line's key, whether or not it can embed. The model family the vectors are published
/// under names this configuration by its hash, [`ChunkerConfig::identity`], so a copy that
/// drifted from the file would be another `chunking_identity`, and the tests pin it to the
/// published one. The column is keyed under its [`ChunkerConfig::anchor`] (no windows).
pub fn production_chunking() -> ChunkerConfig {
    ChunkerConfig {
        min_meaningful_chars: 20,
        context_window_lines: 2,
        max_chunk_chars: 512,
        min_embeddable_chars: 5,
        chunking_version: 2,
        embedding_text_version: 2,
        normalization_version: 1,
        window_chars: 512,
        window_overlap_chars: 128,
        max_windows_per_line: 6,
    }
}

/// Pardes uses the same line/window geometry, with its own cleaner and role text.
/// This does not change the production recipe that writes the index's chunkKey column.
pub fn pardes_chunking() -> ChunkerConfig {
    ChunkerConfig {
        embedding_text_version: 3,
        normalization_version: 2,
        ..production_chunking()
    }
}

/// Frozen Daas profile supported by the remote model catalogue.
/// The persisted Meivin key column is deliberately unchanged.
pub fn daas_p256_chunking() -> ChunkerConfig {
    ChunkerConfig {
        chunking_version: 3,
        embedding_text_version: 3,
        normalization_version: 4,
        max_windows_per_line: 255,
        ..production_chunking()
    }
}

/// Candidate recipe. Published legacy vectors keep their original runtime recipe.
pub fn next_production_chunking() -> ChunkerConfig {
    ChunkerConfig {
        chunking_version: 3,
        embedding_text_version: 4,
        max_windows_per_line: 255,
        ..production_chunking()
    }
}

/// Every recipe currently supported by the application's live resolver. Keep this
/// closed independently of offline build recipes: registering a plan does not prove
/// that the interactive resolver can recompute that recipe's keys on a device.
pub fn keyed_chunkings() -> [ChunkerConfig; 5] {
    let production = production_chunking();
    let anchor = production.anchor();
    [
        production,
        anchor,
        pardes_chunking(),
        next_production_chunking(),
        daas_p256_chunking(),
    ]
}

/// The one of [`keyed_chunkings`] whose identity is `identity`.
pub fn keyed_chunking(identity: u64) -> Option<ChunkerConfig> {
    keyed_chunkings()
        .into_iter()
        .find(|chunking| chunking.identity() == identity)
}

/// [`production_chunking`], resolved once to the code that applies it.
static PRODUCTION_CHUNKER: Lazy<Chunker> = Lazy::new(|| {
    Chunker::new(production_chunking())
        .expect("the production chunking is one the pinned sidecar implements")
});

/// The `chunkKey` column value of every line of a book, in order: the line's
/// [`ChunkKey::column_value`] when the production recipe embeds it, and `0` when it does not.
///
/// `lines` is the whole book as the index stores it — each line's text and the section it
/// belongs to — since a short line borrows its neighbours' text. The answers are the
/// sidecar's `Chunker::chunk_keys`, computed in parallel: a line's text comes from its
/// window alone, and the SHA-256 over it is most of the cost.
pub fn column_values(lines: &[LineRef<'_>]) -> Vec<u64> {
    let chunker = &*PRODUCTION_CHUNKER;
    let streamed = *STREAMED_KEYS;
    (0..lines.len())
        .into_par_iter()
        .map(|index| {
            if streamed {
                return streamed_column_value(lines, index);
            }
            chunker
                .embedded_text(lines, index)
                .map_or(0, |text| ChunkKey::of(&text).column_value())
        })
        .collect()
}

pub fn column_values_with_notes(lines: &[LineRef<'_>], notes: &[Vec<String>]) -> Vec<u64> {
    column_values_with_note_slices(lines, notes)
}

/// [`column_values_with_notes`] over borrowed note lists.
pub fn column_values_with_note_slices<N: AsRef<[String]> + Sync>(
    lines: &[LineRef<'_>],
    notes: &[N],
) -> Vec<u64> {
    assert_eq!(lines.len(), notes.len());
    if production_chunking().embedding_text_version != 4 {
        return column_values(lines);
    }
    keys_with_notes(&PRODUCTION_CHUNKER, lines, notes)
}

fn keys_with_notes<N: AsRef<[String]> + Sync>(
    chunker: &Chunker,
    lines: &[LineRef<'_>],
    notes: &[N],
) -> Vec<u64> {
    (0..lines.len())
        .into_par_iter()
        .map(|index| {
            chunker
                .embedded_windows_with_notes(lines, index, notes[index].as_ref())
                .first()
                .map_or(0, |window| ChunkKey::of(&window.text).column_value())
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    static INDEX_CHUNKING: std::cell::RefCell<Option<ChunkerConfig>> =
        const { std::cell::RefCell::new(None) };
}

/// The recipe books' chunkKey columns are prepared under: [`production_chunking`], or in tests
/// one set on the preparing thread by [`with_index_chunking`].
pub(crate) fn index_chunking() -> ChunkerConfig {
    #[cfg(test)]
    if let Some(chunking) = INDEX_CHUNKING.with(|chunking| chunking.borrow().clone()) {
        return chunking;
    }
    production_chunking()
}

#[cfg(test)]
pub(crate) fn with_index_chunking<T>(chunking: ChunkerConfig, run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            INDEX_CHUNKING.with(|chunking| chunking.borrow_mut().take());
        }
    }
    INDEX_CHUNKING.with(|current| *current.borrow_mut() = Some(chunking));
    let _reset = Reset;
    run()
}

/// [`column_values_with_note_slices`] under `chunking`, one of [`index_chunking`]'s recipes.
pub(crate) fn column_values_under<N: AsRef<[String]> + Sync>(
    chunking: &ChunkerConfig,
    lines: &[LineRef<'_>],
    notes: &[N],
) -> Vec<u64> {
    if *chunking == production_chunking() {
        return column_values_with_note_slices(lines, notes);
    }
    assert_eq!(lines.len(), notes.len());
    let chunker = Chunker::new(chunking.clone()).expect("a recipe the sidecar implements");
    if chunking.embedding_text_version == 4 {
        return keys_with_notes(&chunker, lines, notes);
    }
    (0..lines.len())
        .into_par_iter()
        .map(|index| {
            chunker
                .embedded_text(lines, index)
                .map_or(0, |text| ChunkKey::of(&text).column_value())
        })
        .collect()
}

/// The sidecar's key of each line, one by one: what [`column_values`] must give.
#[cfg(test)]
pub(crate) fn sidecar_column_values(lines: &[LineRef<'_>]) -> Vec<u64> {
    (0..lines.len())
        .map(|index| {
            PRODUCTION_CHUNKER
                .embedded_text(lines, index)
                .map_or(0, |text| ChunkKey::of(&text).column_value())
        })
        .collect()
}

/// Whether the production chunker is the recipe [`streamed_column_value`] follows.
static STREAMED_KEYS: Lazy<bool> = Lazy::new(|| {
    use otzaria_semantic_search::semantic::recipe::{
        ChunkingAlgorithm, EmbeddingTextRecipe, TextNormalizationRecipe,
    };
    let config = production_chunking().anchor();
    Chunker::new(config.clone())
        .expect("the production anchor recipe is supported")
        .recipe()
        == (
            ChunkingAlgorithm::AnchoredLine,
            EmbeddingTextRecipe::RolePrefixedLineOrNeighbourContext,
            TextNormalizationRecipe::AsSuppliedByCorpus,
        )
        && (
            config.min_embeddable_chars,
            config.min_meaningful_chars,
            config.context_window_lines,
            config.max_chunk_chars,
        ) == (5, 20, 2, 512)
});

/// `ChunkKey::of(&chunker.embedded_text(lines, index)).column_value()` (0 for `None`) for the
/// production recipe, hashing the line in place: the sidecar builds the text first, a copy
/// of the line and another with its prefix. Short lines still join their window.
fn streamed_column_value(lines: &[LineRef<'_>], index: usize) -> u64 {
    use otzaria_semantic_search::semantic::recipe::PASSAGE_PREFIX;
    use sha2::{Digest, Sha256};
    let text = lines[index].text;
    let char_count = text.trim().chars().take(20).count();
    if char_count < 5 {
        return 0;
    }
    let context;
    let embedding_text = if char_count < 20 {
        context = context_text(lines, index);
        context.as_str()
    } else {
        text
    };
    let trimmed = embedding_text.trim();
    let truncated = match trimmed.char_indices().nth(512) {
        Some((end, _)) => &trimmed[..end],
        None => trimmed,
    };
    let passage = truncated.trim();
    if passage.is_empty() {
        return 0;
    }
    let digest = Sha256::new()
        .chain_update(PASSAGE_PREFIX.as_bytes())
        .chain_update(passage.as_bytes())
        .finalize();
    u64::from_be_bytes(digest[..8].try_into().expect("a digest holds 32 bytes"))
}

/// The production recipe's text for a short line: it and up to two neighbours on each side
/// within its section, joined with spaces.
fn context_text(lines: &[LineRef<'_>], index: usize) -> String {
    let section = lines[index].section;
    let mut start = index;
    while start > 0 && index - start < 2 && lines[start - 1].section == section {
        start -= 1;
    }
    let mut end = index;
    while end + 1 < lines.len() && end - index < 2 && lines[end + 1].section == section {
        end += 1;
    }
    lines[start..=end]
        .iter()
        .map(|line| line.text)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The key of the line at `ordinal` of a book, computed again from what the index stores:
/// the text of the line and of its neighbours within the recipe's context window,
/// and the `sectionId` each belongs to. `None` when the production recipe does not embed the
/// line, and for a PDF's line, which no vector is built from.
///
/// `book` is the book's documents in line order: the whole book, or any stretch of it that
/// holds the line and its neighbours on each side within the window — fewer only where the
/// book ends. Nothing further out is read, so a check costs at most five documents, and one
/// for a line long enough to stand alone, which is embedded as its own text.
///
/// For a line `add_text_book` added, under this build's recipe, this is the key whose
/// [`ChunkKey::column_value`] the `chunkKey` column holds (`0` for `None`). An index with no
/// column this build uses is asked this instead; and since this is the whole 128-bit key, it
/// is also what a result is checked against before it is shown.
pub fn recompute_chunk_key(
    searcher: &Searcher,
    book: &[DocAddress],
    ordinal: usize,
) -> Result<Option<ChunkKey>> {
    let mut keys = recompute_chunk_keys(searcher, book, ordinal..ordinal + 1)?;
    Ok(keys.pop().flatten())
}

/// [`recompute_chunk_key`] for every line of `lines`, a range of positions in `book`,
/// reading the stretch they and their windows span once: what re-anchoring a hit around
/// its hint, or checking a page of results from one book, asks.
pub fn recompute_chunk_keys(
    searcher: &Searcher,
    book: &[DocAddress],
    lines: std::ops::Range<usize>,
) -> Result<Vec<Option<ChunkKey>>> {
    recompute_chunk_keys_for(searcher, book, lines, &production_chunking())
}

pub fn recompute_chunk_keys_for(
    searcher: &Searcher,
    book: &[DocAddress],
    lines: std::ops::Range<usize>,
    config: &ChunkerConfig,
) -> Result<Vec<Option<ChunkKey>>> {
    let chunker = Chunker::new(config.clone())?;

    anyhow::ensure!(
        lines.start < lines.end && lines.end <= book.len(),
        "lines {lines:?} are not in a book of {} line(s)",
        book.len()
    );
    let schema = searcher.schema();
    let is_pdf_field = schema.get_field("isPdf")?;

    // One line long enough to stand alone is embedded as its own text, whatever its
    // neighbours say: what checking a resolved line asks, most of the time, at one document
    // instead of five.
    if lines.len() == 1 {
        let address = book[lines.start];
        let document: TantivyDocument = crate::doc_store::load_document(searcher, address)
            .with_context(|| format!("reading the document at {address:?}"))?;
        if document
            .get_first(is_pdf_field)
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            return Ok(vec![None]);
        }
        let text = key_texts_for(searcher, config, &[(address, document)])?
            .pop()
            .expect("one text for one document");
        if text.trim().chars().count() >= config.min_meaningful_chars {
            let alone = [LineRef {
                text: &text,
                section: 0,
            }];
            return Ok(vec![chunker
                .embedded_text(&alone, 0)
                .map(|text| ChunkKey::of(&text))]);
        }
    }

    let reach = config.context_window_lines;
    let start = lines.start.saturating_sub(reach);
    let end = (lines.end - 1).saturating_add(reach).min(book.len() - 1);
    let mut documents = Vec::with_capacity(end - start + 1);
    let mut sections = Vec::with_capacity(end - start + 1);
    let mut pdf = Vec::with_capacity(end - start + 1);
    // Opened once per segment: opening a column reads its whole block index.
    let mut section_columns: Vec<Option<crate::derived_columns::SectionIdColumn>> =
        vec![None; searcher.segment_readers().len()];
    let mut loader = crate::doc_store::DocumentLoader::new(searcher);
    for &address in &book[start..=end] {
        let document: TantivyDocument = loader
            .load(address)
            .with_context(|| format!("reading the document at {address:?}"))?;
        pdf.push(
            document
                .get_first(is_pdf_field)
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        );
        documents.push((address, document));
        // FAST and not stored, so read from its column.
        let column = match &mut section_columns[address.segment_ord as usize] {
            Some(column) => column,
            unopened => unopened.insert(crate::derived_columns::SectionIdColumn::open(
                searcher.segment_reader(address.segment_ord),
            )?),
        };
        sections.push(
            column
                .first(address.doc_id)
                .with_context(|| format!("the document at {address:?} has no sectionId"))?,
        );
    }
    let texts = semantic_texts(searcher, &documents, config.embedding_text_version == 4)?;
    anyhow::ensure!(
        texts
            .iter()
            .all(|line| line.status != TextStatus::Unavailable),
        "a semantic line source is unavailable"
    );
    let window: Vec<LineRef<'_>> = texts
        .iter()
        .zip(&sections)
        .map(|(line, &section)| LineRef {
            text: &line.text,
            section,
        })
        .collect();
    Ok(lines
        .map(|line| {
            let index = line - start;
            if pdf[index] {
                return None;
            }
            chunker
                .embedded_windows_with_notes(&window, index, &texts[index].semantic_notes)
                .first()
                .map(|window| ChunkKey::of(&window.text))
        })
        .collect())
}

pub fn recompute_chunk_keys_with(
    searcher: &Searcher,
    book: &[DocAddress],
    lines: std::ops::Range<usize>,
    chunker: &Chunker,
) -> Result<Vec<Option<ChunkKey>>> {
    recompute_chunk_keys_for(searcher, book, lines, chunker.config())
}

/// Whether the line at `index` is keyed from its own short text alone: keyed, shorter than
/// the recipe's `min_meaningful_chars`, and its key is the key of its own text alone, because
/// every line of its section the recipe joins to it as context (up to `context_window_lines`
/// on each side, until the section ends) adds nothing once the recipe normalizes the text —
/// a heading followed directly by a sub-heading, or by a blank line, such as "פרשת במדבר" or
/// "סימן פז". That key is the same in every book that holds that short line, so it says
/// nothing of the book: such a line makes no book covered, and is not found as a text copied
/// into a book that no record of the set places it in. The key itself is not changed.
/// Otzaria/otzaria#7318.
pub fn keyed_alone_short(lines: &[LineRef<'_>], index: usize, chunker: &Chunker) -> bool {
    let line = &lines[index];
    if line.text.trim().chars().count() >= chunker.config().min_meaningful_chars {
        return false;
    }
    let own = [LineRef {
        text: line.text,
        section: line.section,
    }];
    let text = chunker.embedded_text(lines, index);
    text.is_some() && text == chunker.embedded_text(&own, 0)
}

/// [`keyed_alone_short`] for each of `positions` of `book`, from the index: `Some` when it is
/// known, `None` while a line it depends on cannot be read now — an answer that holds only
/// until the text can be read, so the caller must not keep it. `section` gives a line's
/// `sectionId`; `keyed` says a line holds a key, so its text adds to the key of a short line
/// beside it. A line beside a keyed line of its section is answered without reading; the rest
/// are read together, the line and its unkeyed neighbours of its section, with one loader.
#[cfg(feature = "semantic-integration")]
pub(crate) fn keyed_alone_short_at(
    searcher: &Searcher,
    book: &[DocAddress],
    positions: &[usize],
    section: impl Fn(DocAddress) -> Option<u64>,
    keyed: impl Fn(DocAddress) -> bool,
    chunker: &Chunker,
) -> Result<Vec<Option<bool>>> {
    let config = chunker.config();
    let reach = config.context_window_lines;
    // Per position: the window of its section around it to read (its first position and the
    // sections in it), or the answer without it.
    type Window = std::result::Result<(usize, Vec<u64>), Option<bool>>;
    let windows: Vec<Window> = positions
        .iter()
        .map(|&at| {
            let start = at.saturating_sub(reach);
            let end = at.saturating_add(reach).min(book.len() - 1);
            let sections: Option<Vec<u64>> = book[start..=end]
                .iter()
                .map(|&address| section(address))
                .collect();
            let Some(sections) = sections else {
                return Err(None);
            };
            let own = sections[at - start];
            let same = |near: &usize| sections[*near - start] == own;
            let before = (start..at).rev().take_while(same);
            let after = (at + 1..=end).take_while(same);
            if before.chain(after).any(|near| keyed(book[near])) {
                return Err(Some(false));
            }
            Ok((start, sections))
        })
        .collect();
    let mut wanted: Vec<usize> = Vec::new();
    for (&at, window) in positions.iter().zip(&windows) {
        if let Ok((start, sections)) = window {
            let own = sections[at - start];
            wanted.extend(
                (*start..*start + sections.len()).filter(|&near| sections[near - start] == own),
            );
        }
    }
    wanted.sort_unstable();
    wanted.dedup();
    let mut loader = crate::doc_store::DocumentLoader::new(searcher);
    let documents = wanted
        .iter()
        .map(|&position| {
            let address = book[position];
            let document: TantivyDocument = loader
                .load(address)
                .with_context(|| format!("reading the document at {address:?}"))?;
            Ok((address, document))
        })
        .collect::<Result<Vec<_>>>()?;
    let texts: HashMap<usize, String> =
        semantic_texts(searcher, &documents, config.embedding_text_version == 4)?
            .into_iter()
            .zip(&wanted)
            .filter(|(line, _)| line.status != TextStatus::Unavailable)
            .map(|(line, &position)| (position, line.text))
            .collect();
    Ok(positions
        .iter()
        .zip(&windows)
        .map(|(&at, window)| {
            let (start, sections) = match window {
                Ok(window) => window,
                Err(answer) => return *answer,
            };
            let own = sections[at - start];
            let mut lines = Vec::with_capacity(sections.len());
            for (offset, &line_section) in sections.iter().enumerate() {
                let text = if line_section == own {
                    texts.get(&(start + offset))?.as_str()
                } else {
                    ""
                };
                lines.push(LineRef {
                    text,
                    section: line_section,
                });
            }
            Some(keyed_alone_short(&lines, at - start, chunker))
        })
        .collect())
}

#[cfg(feature = "semantic-integration")]
pub(crate) fn recompute_chunk_keys_at_with(
    searcher: &Searcher,
    lines: &[(&[DocAddress], usize)],
    chunker: &Chunker,
) -> Result<Vec<Option<Option<ChunkKey>>>> {
    recompute_chunk_keys_at_for(searcher, lines, chunker.config())
}
#[cfg(feature = "semantic-integration")]
pub(crate) fn recompute_window_keys_at_with(
    searcher: &Searcher,
    addresses: &[DocAddress],
    chunker: &Chunker,
) -> Result<Vec<Option<WindowKeys>>> {
    recompute_window_keys_at_for(searcher, addresses, chunker.config())
}

/// The text each of `documents` is keyed from: see the module documentation.
fn key_texts_for(
    searcher: &Searcher,
    config: &ChunkerConfig,
    documents: &[(DocAddress, TantivyDocument)],
) -> Result<Vec<String>> {
    semantic_texts(searcher, documents, config.embedding_text_version == 4)?
        .into_iter()
        .zip(documents)
        .map(|(line, (address, _))| match line.status {
            TextStatus::Ok | TextStatus::Stale => Ok(line.text),
            TextStatus::Unavailable => anyhow::bail!(
                "the text of the document at {address:?} is in the library database, which \
                 cannot be read now"
            ),
        })
        .collect()
}

#[cfg(feature = "semantic-integration")]
pub(crate) fn line_texts_for(
    searcher: &Searcher,
    addresses: &[DocAddress],
    config: &ChunkerConfig,
) -> Result<Vec<String>> {
    let mut loader = crate::doc_store::DocumentLoader::new(searcher);
    let documents = addresses
        .iter()
        .map(|&address| {
            let document: TantivyDocument = loader
                .load(address)
                .with_context(|| format!("reading the document at {address:?}"))?;
            Ok((address, document))
        })
        .collect::<Result<Vec<_>>>()?;
    key_texts_for(searcher, config, &documents)
}

/// [`recompute_chunk_key`] for each `(book, position)` of `lines`, every document read once
/// and every library row in one transaction per pass. `None` where that call would fail.
#[cfg(all(test, feature = "semantic-integration"))]
pub(crate) fn recompute_chunk_keys_at(
    searcher: &Searcher,
    lines: &[(&[DocAddress], usize)],
) -> Result<Vec<Option<Option<ChunkKey>>>> {
    recompute_chunk_keys_at_for(searcher, lines, &production_chunking())
}

#[cfg(feature = "semantic-integration")]
pub(crate) fn recompute_chunk_keys_at_for(
    searcher: &Searcher,
    lines: &[(&[DocAddress], usize)],
    config: &ChunkerConfig,
) -> Result<Vec<Option<Option<ChunkKey>>>> {
    let chunker = Chunker::new(config.clone())?;

    struct Read {
        pdf: bool,
        /// `None` when the library database cannot be read now.
        text: Option<String>,
        notes: Vec<String>,
        section: Option<u64>,
    }
    let is_pdf_field = searcher.schema().get_field("isPdf")?;
    let mut section_columns: Vec<Option<crate::derived_columns::SectionIdColumn>> =
        vec![None; searcher.segment_readers().len()];
    let mut read: HashMap<DocAddress, Read> = HashMap::new();
    let mut read_all = |mut addresses: Vec<DocAddress>, read: &mut HashMap<DocAddress, Read>| {
        addresses.sort_unstable();
        addresses.dedup();
        addresses.retain(|address| !read.contains_key(address));
        // Each read decompresses a block of the store; neighbours share one, so they stay
        // on one thread.
        let documents = addresses
            .into_par_iter()
            .with_min_len(8)
            .map_init(
                || crate::doc_store::DocumentLoader::new(searcher),
                |loader, address| {
                    let document: TantivyDocument = loader
                        .load(address)
                        .with_context(|| format!("reading the document at {address:?}"))?;
                    Ok((address, document))
                },
            )
            .collect::<Result<Vec<_>>>()?;
        let texts = semantic_texts(searcher, &documents, config.embedding_text_version == 4)?;
        for ((address, document), line) in documents.iter().zip(texts) {
            let column = match &mut section_columns[address.segment_ord as usize] {
                Some(column) => column,
                unopened => unopened.insert(crate::derived_columns::SectionIdColumn::open(
                    searcher.segment_reader(address.segment_ord),
                )?),
            };
            read.insert(
                *address,
                Read {
                    pdf: document
                        .get_first(is_pdf_field)
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    text: match line.status {
                        TextStatus::Ok | TextStatus::Stale => Some(line.text),
                        TextStatus::Unavailable => None,
                    },
                    notes: line.semantic_notes,
                    section: column.first(address.doc_id),
                },
            );
        }
        anyhow::Ok(())
    };

    read_all(
        lines.iter().map(|&(book, at)| book[at]).collect(),
        &mut read,
    )?;
    let reach = config.context_window_lines;
    let window_of = |book: &[DocAddress], at: usize| {
        at.saturating_sub(reach)..=at.saturating_add(reach).min(book.len() - 1)
    };
    let short = |read: &HashMap<DocAddress, Read>, address: &DocAddress| {
        read[address]
            .text
            .as_ref()
            .is_some_and(|text| text.trim().chars().count() < config.min_meaningful_chars)
    };
    let neighbours: Vec<DocAddress> = lines
        .iter()
        .filter(|&&(book, at)| !read[&book[at]].pdf && short(&read, &book[at]))
        .flat_map(|&(book, at)| window_of(book, at).map(move |near| book[near]))
        .collect();
    read_all(neighbours, &mut read)?;

    Ok(lines
        .iter()
        .map(|&(book, at)| {
            let own = &read[&book[at]];
            if own.pdf {
                return Some(None);
            }
            let text = own.text.as_ref()?;
            if !short(&read, &book[at]) {
                let alone = [LineRef { text, section: 0 }];
                return Some(
                    chunker
                        .embedded_windows_with_notes(&alone, 0, &own.notes)
                        .first()
                        .map(|window| ChunkKey::of(&window.text)),
                );
            }
            let range = window_of(book, at);
            let start = *range.start();
            let window = range
                .map(|near| {
                    let near = &read[&book[near]];
                    Some(LineRef {
                        text: near.text.as_ref()?,
                        section: near.section?,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(
                chunker
                    .embedded_windows_with_notes(&window, at - start, &own.notes)
                    .first()
                    .map(|window| ChunkKey::of(&window.text)),
            )
        })
        .collect())
}

/// Each window past the first a stored line embeds, with its key: only a line longer than the
/// cap has any, and it is keyed from its own text alone.
#[cfg(all(test, feature = "semantic-integration"))]
pub(crate) fn window_keys(text: &str) -> Vec<(u8, ChunkKey)> {
    window_keys_with(text, &PRODUCTION_CHUNKER)
}

#[cfg(all(test, feature = "semantic-integration"))]
pub(crate) fn window_keys_with(text: &str, chunker: &Chunker) -> Vec<(u8, ChunkKey)> {
    if text.trim().chars().count() <= production_chunking().max_chunk_chars {
        return Vec::new();
    }
    let alone = [LineRef { text, section: 0 }];
    chunker
        .embedded_windows(&alone, 0)
        .into_iter()
        .skip(1)
        .map(|window| (window.ordinal, ChunkKey::of(&window.text)))
        .collect()
}

/// Where window `window` of a line is in `text.trim()`, in characters, with the length of
/// that trimmed text; `None` for the first window, and for one the line does not embed.
#[cfg(all(test, feature = "semantic-integration"))]
pub(crate) fn window_span(text: &str, window: u8) -> Option<(std::ops::Range<usize>, usize)> {
    window_span_with(text, window, &PRODUCTION_CHUNKER)
}

#[cfg(feature = "semantic-integration")]
pub(crate) fn window_span_with(
    text: &str,
    window: u8,
    chunker: &Chunker,
) -> Option<(std::ops::Range<usize>, usize)> {
    if window == 0 {
        return None;
    }
    let length = text.trim().chars().count();
    if length <= production_chunking().max_chunk_chars {
        return None;
    }
    let alone = [LineRef { text, section: 0 }];
    chunker
        .embedded_windows(&alone, 0)
        .into_iter()
        .find(|found| found.ordinal == window)
        .map(|found| (found.chars.start as usize..found.chars.end as usize, length))
}

/// A line's windows past the first, each with its key: see [`window_keys`].
#[cfg(feature = "semantic-integration")]
pub(crate) type WindowKeys = std::sync::Arc<[(u8, ChunkKey)]>;

/// [`window_keys`] of the line at each of `addresses`, each document read once; `None` for a
/// line whose text cannot be read now, and nothing for a PDF's.
#[cfg(all(test, feature = "semantic-integration"))]
pub(crate) fn recompute_window_keys_at(
    searcher: &Searcher,
    addresses: &[DocAddress],
) -> Result<Vec<Option<WindowKeys>>> {
    recompute_window_keys_at_for(searcher, addresses, &production_chunking())
}

#[cfg(feature = "semantic-integration")]
pub(crate) fn recompute_window_keys_at_for(
    searcher: &Searcher,
    addresses: &[DocAddress],
    config: &ChunkerConfig,
) -> Result<Vec<Option<WindowKeys>>> {
    let chunker = Chunker::new(config.clone())?;

    let is_pdf_field = searcher.schema().get_field("isPdf")?;
    let documents = addresses
        .par_iter()
        .with_min_len(8)
        .map_init(
            || crate::doc_store::DocumentLoader::new(searcher),
            |loader, &address| {
                let document: TantivyDocument = loader
                    .load(address)
                    .with_context(|| format!("reading the document at {address:?}"))?;
                Ok((address, document))
            },
        )
        .collect::<Result<Vec<_>>>()?;
    let texts = semantic_texts(searcher, &documents, config.embedding_text_version == 4)?;
    Ok(documents
        .par_iter()
        .zip(texts)
        .map(|((_, document), line)| {
            let pdf = document
                .get_first(is_pdf_field)
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            match line.status {
                _ if pdf => Some(std::sync::Arc::from([])),
                TextStatus::Ok | TextStatus::Stale => {
                    let alone = [LineRef {
                        text: &line.text,
                        section: 0,
                    }];
                    Some(
                        chunker
                            .embedded_windows_with_notes(&alone, 0, &line.semantic_notes)
                            .into_iter()
                            .skip(1)
                            .map(|window| (window.ordinal, ChunkKey::of(&window.text)))
                            .collect::<Vec<_>>()
                            .into(),
                    )
                }
                TextStatus::Unavailable => None,
            }
        })
        .collect())
}

/// The positions the key of a short line at `position` of a book of `len` lines is computed
/// over: the line, and up to the recipe's `context_window_lines` on each side for as long as
/// its section runs unbroken — the sidecar's chunker for a line under `min_meaningful_chars`.
/// `section` gives the section of a position; `None` when one the window needs cannot be
/// read.
#[cfg(all(test, feature = "semantic-integration"))]
pub(crate) fn context_window(
    len: usize,
    position: usize,
    section: impl Fn(usize) -> Option<u64>,
) -> Option<std::ops::RangeInclusive<usize>> {
    context_window_for(len, position, section, &production_chunking())
}

#[cfg(feature = "semantic-integration")]
pub(crate) fn context_window_for(
    len: usize,
    position: usize,
    section: impl Fn(usize) -> Option<u64>,
    config: &ChunkerConfig,
) -> Option<std::ops::RangeInclusive<usize>> {
    let reach = config.context_window_lines;
    let own = section(position)?;
    let mut start = position;
    for _ in 0..reach {
        if start == 0 || section(start - 1)? != own {
            break;
        }
        start -= 1;
    }
    let mut end = position;
    for _ in 0..reach {
        if end + 1 >= len || section(end + 1)? != own {
            break;
        }
        end += 1;
    }
    Some(start..=end)
}

/// What a short line's key says of the lines that can hold it, from their windows'
/// `lineHash`es alone. Sound as long as stored lines are trimmed and single-spaced, as
/// `normalize_text_for_indexing` stores them.
#[cfg(feature = "semantic-integration")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeySpan {
    /// The key's text, when no window that does not join to it can hold the key: not for a
    /// line that stands alone, a text the cap may have cut, or one a line alone could be.
    words: Option<Words>,
    /// The first `lineHash` of the line's window that is not 0.
    lead: Option<u64>,
}

/// A text cut at each space, and the `lineHash` of every run of its words a line can be.
#[cfg(feature = "semantic-integration")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Words {
    /// Where two spaces meet: a blank line's place.
    empty: Vec<bool>,
    /// Each run of words that are not empty, `(first, last)`, by its `lineHash`.
    runs: HashMap<u64, Vec<(usize, usize)>>,
}

#[cfg(feature = "semantic-integration")]
impl KeySpan {
    /// Any line may hold the key.
    pub(crate) const ANY: Self = Self {
        words: None,
        lead: None,
    };

    /// The span of the key of a short line whose [`context_window`] holds `texts`, the line's
    /// own `lineHash` being `own`.
    pub(crate) fn joined(texts: &[&str], own: u64) -> Self {
        let lead = texts
            .iter()
            .filter_map(|&text| line_dedup_hashes(&[text]).next())
            .find(|&hash| hash != 0);
        Self {
            words: Words::of(texts, own),
            lead,
        }
    }

    /// Whether a line whose [`context_window`] — were the line short — has the `lineHash`es
    /// `window` can hold the key: whether those lines, in order, can join to its text.
    pub(crate) fn admits(&self, window: &[u64]) -> bool {
        self.words.as_ref().is_none_or(|words| words.admit(window))
    }

    /// Whether `window` begins as the line's own does: the likelier to hold the key.
    pub(crate) fn leads(&self, window: &[u64]) -> bool {
        self.lead
            .is_none_or(|lead| window.iter().find(|&&hash| hash != 0) == Some(&lead))
    }
}

#[cfg(feature = "semantic-integration")]
impl Words {
    fn of(texts: &[&str], own: u64) -> Option<Self> {
        let chunking = production_chunking();
        // A window the cap cuts keeps the key only past a run of spaces, shorter than this.
        let room = 2 * chunking.context_window_lines + 1;
        let joined = texts.join(" ");
        let text = joined.trim();
        let length = text.chars().count();
        if length == 0 || length + room > chunking.max_chunk_chars {
            return None;
        }
        let words: Vec<&str> = text.split(' ').collect();
        let mut runs: HashMap<u64, Vec<(usize, usize)>> = HashMap::new();
        for first in 0..words.len() {
            let end = words[first..]
                .iter()
                .position(|word| word.is_empty())
                .map_or(words.len(), |run| first + run);
            let hashes = line_dedup_hashes(&words[first..end]);
            for (last, hash) in (first..end).zip(hashes) {
                runs.entry(hash).or_default().push((first, last));
            }
        }
        // A line that stands alone is keyed as its own text, whatever its window.
        let alone = runs
            .get(&own)
            .is_some_and(|found| found.contains(&(0, words.len() - 1)));
        if alone && length >= chunking.min_meaningful_chars {
            return None;
        }
        Some(Self {
            empty: words.iter().map(|word| word.is_empty()).collect(),
            runs,
        })
    }

    fn admit(&self, window: &[u64]) -> bool {
        let count = self.empty.len();
        // `at[w]`: the lines so far can be the words before `w`.
        let mut at = vec![false; count + 1];
        let mut next = vec![false; count + 1];
        at[0] = true;
        for &hash in window {
            next.fill(false);
            if hash == 0 {
                // Blank: trimmed before or after the text, or where two spaces meet.
                next[0] = at[0];
                next[count] = at[count];
                for word in 0..count {
                    next[word + 1] |= at[word] && self.empty[word];
                }
            }
            for &(first, last) in self.runs.get(&hash).into_iter().flatten() {
                next[last + 1] |= at[first];
            }
            if !next.contains(&true) {
                return false;
            }
            std::mem::swap(&mut at, &mut next);
        }
        at[count]
    }
}

/// What a `chunkKey` column was computed under, as an index's metadata records it.
///
/// The column is used only when this equals [`ChunkKeyRecipe::current`]. Any other recipe —
/// a line recipe, key function or chunking this build does not compute — makes it count as
/// absent, and the keys are then computed from the stored text instead. Never a reason to
/// rebuild an index: what an index cannot answer from its column, its text still can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChunkKeyRecipe {
    /// [`LINE_TEXT_VERSION`] of the build that wrote the column.
    pub(crate) line_text_version: u32,
    /// The sidecar's [`KEY_VERSION`].
    pub(crate) key_version: u32,
    /// [`ChunkerConfig::identity`] of the chunking the keys were computed with.
    pub(crate) chunking_identity: u64,
}

impl ChunkKeyRecipe {
    /// The recipe this build computes keys under.
    pub(crate) fn current() -> Self {
        Self {
            line_text_version: LINE_TEXT_VERSION,
            key_version: KEY_VERSION,
            chunking_identity: production_chunking().anchor().identity(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::search_engine::{SearchEngine, TextStorage};
    use tantivy::Index;
    use tempfile::TempDir;

    /// Otzaria/otzaria#7318: a line [`keyed_alone_short`] names is keyed from its own text alone, under
    /// every keyed recipe: the same key in every book that holds the line, whatever surrounds it.
    #[test]
    fn a_line_keyed_alone_short_is_keyed_from_its_own_text_alone() {
        let raw = [
            "<h1>חומש במדבר</h1>",
            "<h2>פרשת במדבר</h2>",
            "<h3>פרק א</h3>",
            "וידבר יהוה אל משה במדבר סיני באהל מועד באחד לחדש השני",
            "<h2>סימן פז</h2>",
            "<h3>סעיף א</h3>",
            "קצרה",
            "<h2>הלכות שבת ויום טוב ושאר מועדים</h2>",
            "<h2>סוף</h2>",
        ];
        let sections = crate::semantic_source::sections(&raw);
        let texts: Vec<String> = raw
            .iter()
            .map(|line| crate::semantic_source::prepare_line(line).semantic_text)
            .collect();
        let lines: Vec<LineRef<'_>> = texts
            .iter()
            .zip(&sections)
            .map(|(text, &section)| LineRef { text, section })
            .collect();
        let production = Chunker::new(production_chunking()).unwrap();
        let alone: Vec<bool> = (0..lines.len())
            .map(|index| keyed_alone_short(&lines, index, &production))
            .collect();
        // The headings with a sub-heading after them; not a heading with a line of its
        // section after it, a line under one, a long heading alone, nor a line too short to
        // be keyed at all ("קצרה", "סוף").
        assert_eq!(
            alone,
            [true, true, false, false, true, false, false, false, false]
        );
        for config in keyed_chunkings() {
            let chunker = Chunker::new(config.clone()).unwrap();
            for (index, line) in lines.iter().enumerate() {
                if !keyed_alone_short(&lines, index, &chunker) {
                    continue;
                }
                let own = [LineRef {
                    text: line.text,
                    section: 0,
                }];
                let key = |lines: &[LineRef<'_>], index| {
                    chunker
                        .embedded_windows_with_notes(lines, index, &[])
                        .first()
                        .map(|window| ChunkKey::of(&window.text))
                };
                assert_eq!(key(&lines, index), key(&own, 0), "{:?}", raw[index]);
            }
        }
        // The keys themselves are what they were: the fix reads them, and changes none.
        let keys: Vec<String> = column_values(&lines)
            .iter()
            .map(|value| format!("{value:016x}"))
            .collect();
        assert_eq!(
            keys,
            [
                "7dd57408b0c00528",
                "9a3fcfd83601d509",
                "60f18e2c17f3efd5",
                "26f04da1cee049f1",
                "21ff73563778fdde",
                "3756190161030982",
                "0000000000000000",
                "dd72b3778874758e",
                "0000000000000000",
            ]
        );
    }

    /// Otzaria/otzaria#7318: a blank line of a short line's section adds nothing to its key,
    /// so the line is keyed from its own text alone still; a line with text beside it is not.
    #[test]
    fn a_short_line_with_only_blank_lines_of_its_section_beside_it_is_keyed_alone() {
        let raw = [
            "<h2>פרשת נשא</h2>",
            "",
            "  ",
            "<h3>אות ב</h3>",
            "",
            "ענין אחר לגמרי שאין לו שום וקטור בסט הזה כלל ועיקר",
        ];
        let sections = crate::semantic_source::sections(&raw);
        let texts: Vec<String> = raw
            .iter()
            .map(|line| crate::semantic_source::prepare_line(line).semantic_text)
            .collect();
        let lines: Vec<LineRef<'_>> = texts
            .iter()
            .zip(&sections)
            .map(|(text, &section)| LineRef { text, section })
            .collect();
        let production = Chunker::new(production_chunking()).unwrap();
        let alone: Vec<bool> = (0..lines.len())
            .map(|index| keyed_alone_short(&lines, index, &production))
            .collect();
        assert_eq!(alone, [true, false, false, false, false, false]);
        for config in keyed_chunkings() {
            let chunker = Chunker::new(config.clone()).unwrap();
            let own = [LineRef {
                text: lines[0].text,
                section: 0,
            }];
            let key = |lines: &[LineRef<'_>], index| {
                chunker
                    .embedded_windows_with_notes(lines, index, &[])
                    .first()
                    .map(|window| ChunkKey::of(&window.text))
            };
            assert_eq!(key(&lines, 0), key(&own, 0));
        }
    }

    /// Otzaria/otzaria#7318: a heading is keyed alone exactly when its key is the key of its
    /// own text alone, under every keyed recipe, whatever its section holds beside it: a
    /// neighbour the recipe's normalization erases (a lone "׃" or "־" under Daas) adds
    /// nothing, and one it keeps (an RLM, a "*") does.
    #[test]
    fn keyed_alone_short_is_exactly_a_key_of_the_line_alone() {
        let beside = [
            "", "׃", "־", "׃ ־", "ְ", "\u{feff}", "&nbsp;", "<br>", "<b></b>", "\u{200f}",
            "\u{200b}", "*",
        ];
        for config in keyed_chunkings() {
            let chunker = Chunker::new(config.clone()).unwrap();
            let key = |lines: &[LineRef<'_>], index| {
                chunker
                    .embedded_windows_with_notes(lines, index, &[])
                    .first()
                    .map(|window| ChunkKey::of(&window.text))
            };
            for near in beside {
                for raw in [
                    vec!["<h2>פרשת נשא</h2>", near],
                    vec!["<h2>פרשת נשא</h2>", near, near],
                    vec!["<h1>חומש</h1>", "<h2>פרשת נשא</h2>", near],
                ] {
                    let sections = crate::semantic_source::sections(&raw);
                    let texts: Vec<String> = raw
                        .iter()
                        .map(|line| crate::semantic_source::prepare_line(line).semantic_text)
                        .collect();
                    let lines: Vec<LineRef<'_>> = texts
                        .iter()
                        .zip(&sections)
                        .map(|(text, &section)| LineRef { text, section })
                        .collect();
                    let at = raw.len()
                        - 1
                        - raw
                            .iter()
                            .rev()
                            .position(|line| line.starts_with("<h2>"))
                            .unwrap();
                    let own = [LineRef {
                        text: lines[at].text,
                        section: 0,
                    }];
                    assert_eq!(
                        keyed_alone_short(&lines, at, &chunker),
                        key(&lines, at) == key(&own, 0),
                        "{near:?} in {raw:?}, normalization {}",
                        config.normalization_version
                    );
                }
            }
        }
    }

    /// Random books of short, long, blank and padded lines across section breaks.
    #[test]
    fn streamed_keys_are_the_sidecar_keys() {
        assert!(
            *STREAMED_KEYS,
            "the production recipe is the one the stream follows"
        );
        const WORDS: &[&str] = &[
            "א",
            "בראשית",
            "ברא",
            " ",
            "  ",
            "\t",
            "\u{00A0}",
            "\u{2003}",
            "x",
            "ורמב\"ם",
            "׃",
            "ּ",
            "(א)",
            "שלום עולם ומלואו",
        ];
        let mut state = 0x1234_5678_9ABC_DEF1u64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        for _ in 0..3_000 {
            let line_count = 1 + next(12);
            let mut section = 0u64;
            let texts: Vec<(String, u64)> = (0..line_count)
                .map(|_| {
                    if next(4) == 0 {
                        section += 1;
                    }
                    let words = match next(5) {
                        0 => 0,
                        1 => 1 + next(3),
                        2 => 3 + next(6),
                        3 => 100 + next(150),
                        _ => 8 + next(30),
                    };
                    let text: String = (0..words).map(|_| WORDS[next(WORDS.len())]).collect();
                    (text, section)
                })
                .collect();
            let lines: Vec<LineRef<'_>> = texts
                .iter()
                .map(|(text, section)| LineRef {
                    text,
                    section: *section,
                })
                .collect();
            assert_eq!(
                column_values(&lines),
                sidecar_column_values(&lines),
                "{texts:?}"
            );
        }
    }

    /// `chunking_identity` in the model family Meivin Round 2's vectors are published under,
    /// the sidecar's `config/models/meivin-round2-onnx/model.json` at the pinned revision.
    const PUBLISHED_CHUNKING_IDENTITY: u64 = 2_685_558_872_390_372_738;

    /// `chunking_identity` of the sidecar's `meivin-round2-windows-onnx/model.json`.
    const WINDOWS_CHUNKING_IDENTITY: u64 = 320_260_894_818_558_297;

    /// The compiled-in chunking is the windows family's; the column stays the published one's.
    #[test]
    fn the_compiled_in_chunking_is_the_one_meivin_round_2_publishes() {
        assert_eq!(production_chunking().identity(), WINDOWS_CHUNKING_IDENTITY);
        assert_eq!(
            production_chunking().anchor().identity(),
            PUBLISHED_CHUNKING_IDENTITY
        );
        assert_eq!(
            keyed_chunkings().map(|chunking| chunking.identity()),
            [
                WINDOWS_CHUNKING_IDENTITY,
                PUBLISHED_CHUNKING_IDENTITY,
                pardes_chunking().identity(),
                next_production_chunking().identity(),
                daas_p256_chunking().identity()
            ]
        );
        assert_eq!(
            keyed_chunking(PUBLISHED_CHUNKING_IDENTITY),
            Some(production_chunking().anchor())
        );
        assert_eq!(daas_p256_chunking().identity(), 5649720201833056504);
        assert_eq!(
            keyed_chunking(5649720201833056504),
            Some(daas_p256_chunking())
        );
        assert_eq!(keyed_chunking(PUBLISHED_CHUNKING_IDENTITY ^ 1), None);
        assert_eq!(
            ChunkKeyRecipe::current(),
            ChunkKeyRecipe {
                line_text_version: 4,
                key_version: 1,
                chunking_identity: PUBLISHED_CHUNKING_IDENTITY,
            }
        );
    }

    /// A long line's further windows are the chunker's past the first; a short line has none.
    #[cfg(feature = "semantic-integration")]
    #[test]
    fn a_long_lines_further_windows_are_the_chunkers() {
        let long = (0..300)
            .map(|word| format!("מילה{word}"))
            .collect::<Vec<_>>()
            .join(" ");
        let alone = [LineRef {
            text: &long,
            section: 0,
        }];
        let chunker = Chunker::new(production_chunking()).unwrap();
        let expected: Vec<(u8, ChunkKey)> = chunker
            .embedded_windows(&alone, 0)
            .into_iter()
            .skip(1)
            .map(|window| (window.ordinal, ChunkKey::of(&window.text)))
            .collect();
        assert!(expected.len() >= 3, "{}", expected.len());
        assert_eq!(window_keys(&long), expected);
        assert_eq!(window_keys(&format!("  {long}  ")), expected);

        let within: String = long.chars().take(512).collect();
        assert!(window_keys(&within).is_empty());
        assert_eq!(window_span(&long, 0), None);
        let (span, length) = window_span(&long, 2).unwrap();
        assert_eq!(length, long.chars().count());
        let shown: String = long.chars().skip(span.start).take(span.len()).collect();
        let window = &chunker.embedded_windows(&alone, 0)[2];
        assert_eq!(window.ordinal, 2);
        assert!(window.text.ends_with(shown.as_str()), "{shown}");
        assert_eq!(window_span(&long, 200), None);
    }

    /// A synthetic book, raw as `add_text_book` receives it, with a line on every branch of
    /// the recipe: a heading that opens a section and is short, so it borrows the lines
    /// after it; a line that stands alone; one under five characters, skipped but still
    /// context; one whose tags and niqqud normalization removes; a blank one, which context
    /// joins as an empty string; a section edge context stops at; and a line past the
    /// 512-character cap, whose 512th character is a space recipe 2 drops.
    fn book() -> String {
        [
            "<h2>פרק ראשון</h2>".to_string(),
            "שורה ארוכה דיה כדי לעמוד בפני עצמה".to_string(),
            "קצרה".to_string(),
            "<b>שורה</b> קצרה".to_string(),
            String::new(),
            "שָׁלוֹם עֲלֵיכֶם".to_string(),
            "<h2>פרק שני</h2>".to_string(),
            "abcdefg ".repeat(80),
            "סוף".to_string(),
        ]
        .join("\n")
    }

    /// What `book()` stores, line by line: the text every key is computed from.
    fn stored() -> Vec<String> {
        vec![
            "פרק ראשון".to_string(),
            "שורה ארוכה דיה כדי לעמוד בפני עצמה".to_string(),
            "קצרה".to_string(),
            "שורה קצרה".to_string(),
            String::new(),
            "שלום עליכם".to_string(),
            "פרק שני".to_string(),
            // The raw line's last space is trimmed: 639 characters.
            ["abcdefg"; 80].join(" "),
            "סוף".to_string(),
        ]
    }

    /// The column `book()` must get, computed outside this crate with Python's hashlib alone,
    /// so neither the recipe nor SHA-256 can drift with the code. The embedded strings were
    /// written out by hand from the recipe — `P = "[PASSAGE] "`, `L1` the second line,
    /// `L7 = " ".join(["abcdefg"] * 80)` and `cap(t) = t.strip()[:512].rstrip()` — and each
    /// value is `int.from_bytes(hashlib.sha256(s.encode()).digest()[:8], "big")`:
    ///
    /// | line | embedded as |
    /// | --- | --- |
    /// | 0 | `P + "פרק ראשון " + L1 + " קצרה"` |
    /// | 1 | `P + L1` |
    /// | 2 | not embedded: four characters |
    /// | 3 | `P + L1 + " קצרה שורה קצרה  שלום עליכם"`, the blank line a second space |
    /// | 4 | not embedded: blank |
    /// | 5 | `P + "שורה קצרה  שלום עליכם"`, stopped by the heading after it |
    /// | 6 | `P + cap("פרק שני " + L7 + " סוף")`, 511 characters after the prefix |
    /// | 7 | `P + cap(L7)`, 511 characters after the prefix |
    /// | 8 | not embedded: three characters |
    const GOLDEN: [u64; 9] = [
        14_486_376_462_059_397_028,
        3_513_560_321_072_629_322,
        0,
        14_656_262_133_556_633_992,
        0,
        6_853_974_869_505_662_655,
        17_229_778_065_505_227_803,
        6_624_076_032_601_917_199,
        0,
    ];

    /// An index of the one book `text`, committed, and a fresh searcher over it.
    fn indexed(dir: &TempDir, text: String) -> Searcher {
        let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
        engine
            .add_text_book_placed(
                "ספר בדיקה".to_string(),
                "/בדיקה".to_string(),
                "/books/test.txt".to_string(),
                3,
                0,
                text,
                None,
                TextStorage::InIndex,
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        drop(engine);
        Index::open_in_dir(dir.path())
            .unwrap()
            .reader()
            .unwrap()
            .searcher()
    }

    /// Every live document by id: its address, its stored text and what its `chunkKey`
    /// column holds, `None` where it holds nothing.
    fn rows(searcher: &Searcher) -> Vec<(u64, DocAddress, String, Option<u64>)> {
        let text = searcher.schema().get_field("textStored").unwrap();
        let mut rows = Vec::new();
        for (segment_ord, reader) in searcher.segment_readers().iter().enumerate() {
            let ids = reader.fast_fields().u64("id").unwrap();
            let keys = reader.fast_fields().column_opt::<u64>("chunkKey").unwrap();
            for doc in reader.doc_ids_alive() {
                let address = DocAddress::new(segment_ord as u32, doc);
                let stored: TantivyDocument = searcher.doc(address).unwrap();
                rows.push((
                    ids.first(doc).unwrap(),
                    address,
                    stored
                        .get_first(text)
                        .and_then(|value| value.as_str())
                        .unwrap()
                        .to_string(),
                    keys.as_ref().and_then(|keys| keys.first(doc)),
                ));
            }
        }
        rows.sort_by_key(|row| row.0);
        rows
    }

    #[test]
    fn a_fixed_book_is_keyed_as_python_computes_it() {
        let dir = TempDir::new().unwrap();
        let rows = rows(&indexed(&dir, book()));

        let texts: Vec<String> = rows.iter().map(|row| row.2.clone()).collect();
        assert_eq!(texts, stored(), "what the keys are computed from");

        let column: Vec<Option<u64>> = rows.iter().map(|row| row.3).collect();
        assert_eq!(column, GOLDEN.map(Some).to_vec());
    }

    #[cfg(feature = "semantic-integration")]
    #[test]
    fn candidate_source_and_runtime_keys_agree_including_note_only_lines() {
        let dir = TempDir::new().unwrap();
        let raw = [
            "<h1>פתח דבר</h1>",
            "תורה<sup>רלז</sup> ודרך ארץ קדמה לתורה והלכה למעשה",
            "גוף הדברים<sup class='footnote-marker'>א</sup><i class='footnote'>הערה ארוכה שהיא נושא אחר מן השורה העיקרית</i> והמשך הטענה העיקרית",
            "<i class='footnote'>הערת שוליים בלבד ויש בה די מילים להביע עניין עצמאי</i>",
            "כותרת קצרה",
            "שורה שאחר הכותרת צריכה להופיע כהקשר שלה",
        ];
        let searcher = indexed(&dir, raw.join("\n"));
        let rows = rows(&searcher);
        let addresses: Vec<_> = rows.iter().map(|row| row.1).collect();
        let config = next_production_chunking();
        let chunker = Chunker::new(config.clone()).unwrap();
        let prepared: Vec<_> = raw
            .iter()
            .map(|text| crate::semantic_source::prepare_line(text))
            .collect();
        let sections = crate::semantic_source::sections(&raw);
        let refs: Vec<_> = prepared
            .iter()
            .zip(sections)
            .map(|(line, section)| LineRef {
                text: &line.semantic_text,
                section,
            })
            .collect();
        let expected: Vec<_> = prepared
            .iter()
            .enumerate()
            .map(|(index, line)| {
                chunker.embedded_windows_with_notes(&refs, index, &line.semantic_notes)
            })
            .collect();
        let keys =
            recompute_chunk_keys_for(&searcher, &addresses, 0..addresses.len(), &config).unwrap();
        let firsts: Vec<_> = expected
            .iter()
            .map(|windows| windows.first().map(|window| ChunkKey::of(&window.text)))
            .collect();
        assert_eq!(keys, firsts);
        let at: Vec<_> = (0..addresses.len())
            .map(|index| (addresses.as_slice(), index))
            .collect();
        assert_eq!(
            recompute_chunk_keys_at_for(&searcher, &at, &config).unwrap(),
            firsts.iter().map(|key| Some(*key)).collect::<Vec<_>>()
        );
        let extra = recompute_window_keys_at_for(&searcher, &addresses, &config).unwrap();
        for (index, windows) in expected.iter().enumerate() {
            let wanted: Vec<_> = windows
                .iter()
                .skip(1)
                .map(|window| (window.ordinal, ChunkKey::of(&window.text)))
                .collect();
            assert_eq!(
                extra[index].as_deref(),
                Some(wanted.as_slice()),
                "line {index}"
            );
        }
        assert!(
            keys[3].is_some(),
            "a note-only line must get its first note's key"
        );
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(
                recompute_chunk_key(&searcher, &addresses, index)
                    .unwrap()
                    .map_or(0, ChunkKey::column_value),
                row.3.unwrap()
            );
        }
    }

    /// What P2's resolver asks an index without a column, and what a displayed result is
    /// checked against: for every line, the key recomputed from the stored window is the
    /// key the column holds — from the whole book, and from the window alone.
    #[test]
    fn every_line_recomputes_to_the_key_its_column_holds() {
        let dir = TempDir::new().unwrap();
        let searcher = indexed(&dir, book());
        let rows = rows(&searcher);
        let book: Vec<DocAddress> = rows.iter().map(|row| row.1).collect();
        let reach = production_chunking().context_window_lines;

        for (ordinal, row) in rows.iter().enumerate() {
            let key = recompute_chunk_key(&searcher, &book, ordinal).unwrap();
            assert_eq!(
                Some(key.map_or(0, ChunkKey::column_value)),
                row.3,
                "line {ordinal}"
            );
            let start = ordinal.saturating_sub(reach);
            let end = (ordinal + reach).min(book.len() - 1);
            assert_eq!(
                recompute_chunk_key(&searcher, &book[start..=end], ordinal - start).unwrap(),
                key,
                "line {ordinal}, from its window"
            );
        }
        assert!(recompute_chunk_key(&searcher, &book, book.len()).is_err());
    }

    /// Lines recomputed together, in any order, repeated, and from a stretch of the book as
    /// well as from all of it, are keyed as each is alone.
    #[cfg(feature = "semantic-integration")]
    #[test]
    fn keys_recomputed_together_are_those_recomputed_alone() {
        let dir = TempDir::new().unwrap();
        let searcher = indexed(&dir, book());
        let book: Vec<DocAddress> = rows(&searcher).iter().map(|row| row.1).collect();
        let stretch = &book[1..=5];
        let mut lines: Vec<(&[DocAddress], usize)> = (0..book.len())
            .rev()
            .map(|at| (book.as_slice(), at))
            .collect();
        lines.extend((0..stretch.len()).map(|at| (stretch, at)));
        lines.push((book.as_slice(), 3));

        let together = recompute_chunk_keys_at(&searcher, &lines).unwrap();
        for (&(docs, at), key) in lines.iter().zip(together) {
            let alone = recompute_chunk_key(&searcher, docs, at).unwrap();
            assert_eq!(key, Some(alone), "line {at} of {}", docs.len());
        }
    }

    /// A PDF's pages are not the library's text: their column holds 0, and nothing
    /// recomputes a key for them, nor further windows for one past the cap.
    #[test]
    fn a_pdf_line_has_no_key() {
        use crate::api::search_engine::PdfPageInput;

        let long = (0..300)
            .map(|word| format!("מילה{word}"))
            .collect::<Vec<_>>()
            .join(" ");
        let dir = TempDir::new().unwrap();
        let mut engine = SearchEngine::new(dir.path().to_str().unwrap());
        engine
            .add_pdf_book_placed(
                "ספר סרוק".to_string(),
                "/בדיקה".to_string(),
                "/books/scan.pdf".to_string(),
                4,
                0,
                vec![
                    PdfPageInput {
                        page_index: 0,
                        reference: "עמוד 1".to_string(),
                        text: "שורה ארוכה דיה כדי לעמוד בפני עצמה".to_string(),
                    },
                    PdfPageInput {
                        page_index: 1,
                        reference: "עמוד 2".to_string(),
                        text: long.clone(),
                    },
                ],
                None,
            )
            .unwrap();
        engine.commit().unwrap();
        drop(engine);
        let searcher = Index::open_in_dir(dir.path())
            .unwrap()
            .reader()
            .unwrap()
            .searcher();

        let rows = rows(&searcher);
        assert_eq!(rows.len(), 2);
        let book: Vec<DocAddress> = rows.iter().map(|row| row.1).collect();
        for (ordinal, row) in rows.iter().enumerate() {
            assert_eq!(row.3, Some(0));
            assert_eq!(
                recompute_chunk_key(&searcher, &book, ordinal).unwrap(),
                None
            );
        }
        #[cfg(feature = "semantic-integration")]
        {
            assert_eq!(
                recompute_chunk_keys_at(&searcher, &[(&book, 0), (&book, 1)]).unwrap(),
                [Some(None), Some(None)]
            );
            assert_eq!(rows[1].2, long);
            assert!(!window_keys(&long).is_empty());
            let windows = recompute_window_keys_at(&searcher, &book).unwrap();
            assert_eq!(
                windows
                    .iter()
                    .map(|keys| keys.as_deref())
                    .collect::<Vec<_>>(),
                [Some(&[][..]), Some(&[][..])]
            );
        }
    }

    /// The parallel computation answers what the sidecar's own `chunk_keys` answers, on
    /// books with sections, blank lines, short lines and lines past the cap.
    #[test]
    fn the_column_values_are_the_sidecars_chunk_keys() {
        let mut state: u64 = 0x5eed;
        let mut next = move |bound: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % bound
        };
        for _ in 0..200 {
            let mut section = 0u64;
            let texts: Vec<String> = (0..next(40) + 1)
                .map(|_| match next(5) {
                    0 => String::new(),
                    1 => "קצר".to_string(),
                    2 => "שורה קצרה".to_string(),
                    3 => "מילה "
                        .repeat(next(150) as usize + 1)
                        .trim_end()
                        .to_string(),
                    _ => "שורה ארוכה דיה כדי לעמוד בפני עצמה".to_string(),
                })
                .collect();
            let lines: Vec<LineRef<'_>> = texts
                .iter()
                .map(|text| {
                    if next(6) == 0 {
                        section += 1;
                    }
                    LineRef { text, section }
                })
                .collect();
            let sequential: Vec<u64> = PRODUCTION_CHUNKER
                .chunk_keys(&lines)
                .into_iter()
                .map(|key| key.map_or(0, ChunkKey::column_value))
                .collect();
            assert_eq!(column_values(&lines), sequential);
        }
    }

    /// [`KeySpan`] and [`context_window`] against the sidecar's chunker.
    #[cfg(feature = "semantic-integration")]
    mod spans {
        use super::*;

        /// A repeatable sequence: `next(bound)` in `0..bound`.
        fn sequence(seed: u64) -> impl FnMut(u64) -> u64 {
            let mut state = seed;
            move |bound: u64| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) % bound
            }
        }

        /// The index's `lineHash` of a line.
        fn line_hash(text: &str) -> u64 {
            line_dedup_hashes(&[text]).next().unwrap()
        }

        /// A book of lines with no space inside them — so a text is cut into lines one way
        /// only — on every branch the span takes: blank lines, lines under twelve letters,
        /// short lines with a `lineHash`, lines that stand alone, and lines long enough for
        /// the cap to cut a window; few distinct ones, so that keys recur, and in sections.
        fn book(next: &mut impl FnMut(u64) -> u64) -> (Vec<String>, Vec<u64>) {
            const TEXTS: [&str; 6] = [
                "",
                "קצר",
                "אבגדהוזחטיכלמ",
                "נסעפצקרשתאבגד",
                "שורה_ארוכה_דיה_כדי_לעמוד_בפני_עצמה",
                "אחרת_ארוכה_דיה_כדי_לעמוד_בפני_עצמה",
            ];
            let mut section = 0;
            (0..next(30) + 1)
                .map(|_| {
                    if next(5) == 0 {
                        section += 1;
                    }
                    let text = match next(10) {
                        0 => "א".repeat(next(700) as usize + 100),
                        n => TEXTS[(n as usize - 1) % TEXTS.len()].to_string(),
                    };
                    (text, section)
                })
                .unzip()
        }

        fn lines<'a>(texts: &'a [String], sections: &[u64]) -> Vec<LineRef<'a>> {
            texts
                .iter()
                .zip(sections)
                .map(|(text, &section)| LineRef { text, section })
                .collect()
        }

        /// Blocks of up to three lines, each a section, so a short line's key is its block's
        /// words; half of them an earlier block's words cut at other spaces.
        fn recut(next: &mut impl FnMut(u64) -> u64) -> (Vec<String>, Vec<u64>) {
            const WORDS: [&str; 5] = ["אבגדה", "וזחטי", "כלמנס", "עפ,", "צקרשת"];
            let mut blocks: Vec<Vec<&str>> = Vec::new();
            let (mut texts, mut sections) = (Vec::new(), Vec::new());
            for section in 0..next(12) + 1 {
                let words = match blocks.len() {
                    0 => None,
                    seen => Some(blocks[next(seen as u64) as usize].clone()),
                }
                .filter(|_| next(2) == 0)
                .unwrap_or_else(|| {
                    (0..next(8) + 1)
                        .map(|_| WORDS[next(WORDS.len() as u64) as usize])
                        .collect()
                });
                let mut lines: Vec<String> = Vec::new();
                let mut line: Vec<&str> = Vec::new();
                for (at, word) in words.iter().enumerate() {
                    line.push(word);
                    if at + 1 < words.len() && lines.len() < 2 && next(3) == 0 {
                        lines.push(line.join(" "));
                        line.clear();
                    }
                }
                lines.push(line.join(" "));
                if lines.len() < 3 && next(4) == 0 {
                    lines.insert(next(lines.len() as u64 + 1) as usize, String::new());
                }
                sections.extend(std::iter::repeat_n(section, lines.len()));
                texts.extend(lines);
                blocks.push(words);
            }
            (texts, sections)
        }

        fn is_short(text: &str) -> bool {
            text.trim().chars().count() < production_chunking().min_meaningful_chars
        }

        /// The window is the lines the chunker joins: a short line's text from the whole book
        /// is its text from its window alone, as one section.
        #[test]
        fn the_window_is_the_lines_the_chunker_joins() {
            let mut next = sequence(0x5eed);
            for _ in 0..300 {
                let (texts, sections) = book(&mut next);
                let lines = lines(&texts, &sections);
                for position in 0..lines.len() {
                    if !is_short(&texts[position]) {
                        continue;
                    }
                    let window =
                        context_window(lines.len(), position, |at| Some(sections[at])).unwrap();
                    let alone: Vec<LineRef<'_>> = lines[window.clone()]
                        .iter()
                        .map(|line| LineRef {
                            text: line.text,
                            section: 0,
                        })
                        .collect();
                    assert_eq!(
                        PRODUCTION_CHUNKER.embedded_text(&alone, position - window.start()),
                        PRODUCTION_CHUNKER.embedded_text(&lines, position),
                        "line {position} of {texts:?} in {sections:?}"
                    );
                }
            }
        }

        /// No line that can be a candidate and holds the key is passed over, however its window
        /// is cut into lines; most that do not hold it are.
        #[test]
        fn a_line_that_holds_the_key_is_never_passed_over() {
            let mut next = sequence(0xa11ce);
            let (mut shared, mut recut_shared, mut passed_over) = (0, 0, 0);
            for round in 0..800 {
                let (texts, sections) = if round % 2 == 0 {
                    book(&mut next)
                } else {
                    recut(&mut next)
                };
                let lines = lines(&texts, &sections);
                let keys = PRODUCTION_CHUNKER.chunk_keys(&lines);
                let hashes: Vec<u64> = texts.iter().map(|text| line_hash(text)).collect();
                let window = |position: usize| {
                    context_window(lines.len(), position, |at| Some(sections[at])).unwrap()
                };
                for (position, key) in keys.iter().enumerate() {
                    let Some(key) = key else { continue };
                    let span = if is_short(&texts[position]) {
                        let texts: Vec<&str> =
                            texts[window(position)].iter().map(String::as_str).collect();
                        KeySpan::joined(&texts, hashes[position])
                    } else {
                        KeySpan::ANY
                    };
                    for other in (0..lines.len()).filter(|&other| other != position) {
                        let admitted = span.admits(&hashes[window(other)]);
                        // The resolver's candidates share the line's `lineHash`; a short line
                        // is held to its window whatever its own.
                        let candidate =
                            hashes[other] == hashes[position] || is_short(&texts[other]);
                        if keys[other] == Some(*key) && candidate {
                            shared += 1;
                            if hashes[window(other)] != hashes[window(position)] {
                                recut_shared += 1;
                            }
                            assert!(
                                admitted,
                                "line {other} holds line {position}'s key: {texts:?} in \
                                 {sections:?}, {span:?}"
                            );
                        } else if !admitted {
                            passed_over += 1;
                        }
                    }
                }
            }
            assert!(shared > 1_000, "{shared} pairs shared a key");
            assert!(recut_shared > 1_000, "{recut_shared} pairs were cut apart");
            assert!(passed_over > 10_000, "{passed_over} pairs were passed over");
        }

        /// A short line's span by hand.
        #[test]
        fn a_span_admits_every_cut_of_its_text_and_nothing_else() {
            let short = "ויאמר משה אל העם";
            let window = [
                "ויקרא משה אל כל ישראל ויאמר אליהם",
                "שמע ישראל את החוקים ואת המשפטים",
                short,
                "אשר אנכי דובר באזניכם היום",
                "ולמדתם אותם ושמרתם לעשותם",
            ];
            let hashes =
                |texts: &[&str]| -> Vec<u64> { texts.iter().map(|t| line_hash(t)).collect() };
            let own = hashes(&window);
            let span = KeySpan::joined(&window, line_hash(short));
            assert!(span.admits(&own) && span.leads(&own));
            // Its first two lines cut at another space: admitted, and tried after those that
            // begin as it does.
            let resplit = hashes(&[
                "ויקרא משה אל כל ישראל",
                "ויאמר אליהם שמע ישראל את החוקים ואת המשפטים",
                short,
                window[3],
                window[4],
            ]);
            assert!(span.admits(&resplit) && !span.leads(&resplit));
            // Blank lines at either end are trimmed.
            assert!(span.admits(&[&[0][..], &own[..]].concat()));
            assert!(span.admits(&[&own[..], &[0]].concat()));
            // Out of order, short of the text, past it, or with a line it does not hold.
            assert!(!span.admits(&[own[1], own[0], own[2], own[3], own[4]]));
            assert!(!span.admits(&own[..4]));
            assert!(!span.admits(&[&own[1..], &[line_hash("שורה אחרת שאינה בטקסט כלל")]].concat()));
            assert!(!span.admits(&[own[0], own[1], own[2], 0, own[4]]));

            // A blank line inside the text is a place two spaces meet.
            let span = KeySpan::joined(&[window[0], "", short], line_hash(short));
            assert!(span.admits(&[own[0], 0, own[2]]));
            assert!(!span.admits(&[own[0], own[2]]));

            // A text the cap may cut, and one a line standing alone could be, rule nothing out.
            let long = "א".repeat(600);
            let anything = [line_hash("שורה אחרת שאינה בטקסט כלל"), 0, 7];
            for texts in [[short, &long, ""], ["—", short, "—"]] {
                assert!(KeySpan::joined(&texts, line_hash(short)).admits(&anything));
            }
            assert!(KeySpan::ANY.admits(&anything) && KeySpan::ANY.leads(&anything));
        }

        /// Within a few characters of the cap a window can go on without changing its key:
        /// the cap ends the text on the separator before the next line — after a blank line's
        /// too — and the recipe drops it. So a text that close to the cap is not held to be
        /// whole, and a longer window that holds its key is not passed over.
        #[test]
        fn a_window_that_goes_on_past_the_cap_can_hold_the_key() {
            let short = "אבגדהוזחטיכלמ";
            let after = "שורה_ארוכה_דיה_כדי_לעמוד_בפני_עצמה";
            for (long, blanks) in [(497, 0), (497, 1), (496, 1), (495, 2)] {
                let long = "ב".repeat(long);
                // The text alone in its section, and again with more after it in another.
                let mut texts = vec![long.clone(), short.to_string(), long, short.to_string()];
                texts.extend(std::iter::repeat_n(String::new(), blanks));
                texts.push(after.to_string());
                let sections: Vec<u64> = (0..texts.len()).map(|at| u64::from(at >= 2)).collect();
                let lines = lines(&texts, &sections);
                let keys = PRODUCTION_CHUNKER.chunk_keys(&lines);
                assert_eq!(keys[1], keys[3], "{blanks} blank line(s)");
                assert!(keys[1].is_some());

                let hashes: Vec<u64> = texts.iter().map(|text| line_hash(text)).collect();
                let window = |position: usize| {
                    context_window(lines.len(), position, |at| Some(sections[at])).unwrap()
                };
                let own = window(1);
                let own_texts: Vec<&str> = texts[own.clone()].iter().map(String::as_str).collect();
                let span = KeySpan::joined(&own_texts, hashes[1]);
                assert!(
                    span.admits(&hashes[window(3)]),
                    "{blanks} blank line(s): {span:?}"
                );
            }
        }
    }
}
