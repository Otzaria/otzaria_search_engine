//! Bounds on hydrating a page of hits: batches by estimated text bytes, stored texts moved
//! out of their documents, and token scans that stop once the search is cancelled.

use std::cell::RefCell;
use std::ops::Range;

use tantivy::fieldnorm::FieldNormReader;
use tantivy::schema::{Field, Value};
use tantivy::tokenizer::{
    BoxTokenStream, TextAnalyzer, Token, TokenFilter, TokenStream, Tokenizer,
};
use tantivy::{DocAddress, Searcher, TantivyDocument};

use crate::lexical_cancellation::LexicalFlag;

/// Estimated text bytes one hydration batch loads at most (a batch always holds one hit).
const BATCH_BYTES: usize = 16 << 20;
/// A token of indexed Hebrew text and the separator after it, in UTF-8 bytes.
const BYTES_PER_TOKEN: usize = 12;
/// Stored-text bytes from which a line moves out of its document instead of being copied.
pub(crate) const MOVE_TEXT_FROM: usize = 64 << 10;
/// Tokens a cancellable scan passes between two looks at its flag.
const CHECK_EVERY: u32 = 1_024;

#[cfg(test)]
thread_local! {
    static TEST_BATCH_BYTES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn batch_bytes() -> usize {
    #[cfg(test)]
    if let Some(bytes) = TEST_BATCH_BYTES.with(|cell| cell.get()) {
        return bytes;
    }
    BATCH_BYTES
}

/// Runs `run` with hydration batches of `bytes` on this thread.
#[cfg(test)]
pub(crate) fn with_batch_bytes<T>(bytes: usize, run: impl FnOnce() -> T) -> T {
    let previous = TEST_BATCH_BYTES.with(|cell| cell.replace(Some(bytes)));
    let result = run();
    TEST_BATCH_BYTES.with(|cell| cell.set(previous));
    result
}

/// Each hit's display bytes, estimated from `field`'s token count (its fieldnorm) without
/// loading the text; `copies` renderings of it are derived. With `next_lines`, a hit whose
/// phrase may continue (`lineLast`) also counts the document after it, the likely next line
/// cross-line snippets load. 0 where a segment keeps no norms.
pub(crate) fn estimated_bytes(
    searcher: &Searcher,
    field: Field,
    addresses: &[DocAddress],
    copies: usize,
    next_lines: bool,
) -> Vec<usize> {
    let mut segments = Vec::new();
    addresses
        .iter()
        .map(|address| {
            let ordinal = address.segment_ord as usize;
            if segments.len() <= ordinal {
                segments.resize_with(ordinal + 1, || None);
            }
            let (norms, last) = segments[ordinal].get_or_insert_with(|| {
                let reader = searcher.segment_reader(address.segment_ord);
                let last = next_lines
                    .then(|| {
                        reader
                            .fast_fields()
                            .u64(crate::cross_line::LINE_LAST_FIELD)
                            .ok()
                    })
                    .flatten();
                (reader.get_fieldnorms_reader(field).ok(), last)
            });
            let Some(norms) = norms.as_ref() else {
                return 0;
            };
            let tokens = |doc| norms.fieldnorm(doc) as usize * BYTES_PER_TOKEN;
            let next = last
                .as_ref()
                .filter(|last| last.first(address.doc_id).is_some_and(|v| v > 0))
                .and_then(|_| address.doc_id.checked_add(1))
                .filter(|&doc| doc < searcher.segment_reader(address.segment_ord).max_doc())
                .map_or(0, tokens);
            tokens(address.doc_id)
                .saturating_mul(copies)
                .saturating_add(next)
        })
        .collect()
}

/// Whether the page fits one batch by an upper bound of [`estimated_bytes`] that counts every
/// hit's next document, so `lineLast` is never opened (the common case).
pub(crate) fn fits_one_batch(
    searcher: &Searcher,
    field: Field,
    addresses: &[DocAddress],
    copies: usize,
    next_lines: bool,
    budget: usize,
) -> bool {
    let mut norms: Option<(u32, u32, Option<FieldNormReader>)> = None;
    let mut total = 0usize;
    for address in addresses {
        if !matches!(norms, Some((ordinal, ..)) if ordinal == address.segment_ord) {
            let reader = searcher.segment_reader(address.segment_ord);
            let fieldnorms = reader.get_fieldnorms_reader(field).ok();
            norms = Some((address.segment_ord, reader.max_doc(), fieldnorms));
        }
        let Some((_, max_doc, Some(reader))) = norms.as_ref() else {
            continue;
        };
        let tokens = |doc| reader.fieldnorm(doc) as usize * BYTES_PER_TOKEN;
        let next = address
            .doc_id
            .checked_add(1)
            .filter(|&doc| next_lines && doc < *max_doc)
            .map_or(0, tokens);
        total = total.saturating_add(tokens(address.doc_id).saturating_mul(copies));
        total = total.saturating_add(next);
        if total > budget {
            return false;
        }
    }
    true
}

/// Consecutive ranges of `estimates`, each within `budget` bytes or a single hit.
pub(crate) fn batches(estimates: &[usize], budget: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut bytes = 0usize;
    for (i, &estimate) in estimates.iter().enumerate() {
        if i > start && bytes.saturating_add(estimate) > budget {
            out.push(start..i);
            start = i;
            bytes = 0;
        }
        bytes = bytes.saturating_add(estimate);
    }
    if start < estimates.len() {
        out.push(start..estimates.len());
    }
    out
}

/// `document` without `drop`, and `text`'s first value moved out of the document's buffer
/// (a copy only where the value is not found there). `text` should be one of `drop`.
pub(crate) fn split_stored_text(
    mut document: TantivyDocument,
    text: Field,
    drop: &[Field],
) -> (TantivyDocument, Option<String>) {
    let Some(value) = document.get_first(text).and_then(|value| value.as_str()) else {
        return (document, None);
    };
    let start = (value.as_ptr() as usize).wrapping_sub(document.node_data.as_ptr() as usize);
    // In place only for valid UTF-8 inside the buffer; anything else is copied as before.
    let range = start
        .checked_add(value.len())
        .filter(|&end| end <= document.node_data.len())
        .map(|end| start..end)
        .filter(|range| std::str::from_utf8(&document.node_data[range.clone()]).is_ok());
    let copied = range.is_none().then(|| value.to_string());
    let mut slim = TantivyDocument::new();
    for (field, value) in document.field_values() {
        if !drop.contains(&field) {
            slim.add_field_value(field, value);
        }
    }
    let Some(range) = range else {
        return (slim, copied);
    };
    let mut bytes = std::mem::take(&mut document.node_data);
    bytes.truncate(range.end);
    bytes.drain(..range.start);
    bytes.shrink_to_fit();
    // Validated above, so the lossy branch is never taken; it only keeps this panic-free.
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|invalid| String::from_utf8_lossy(invalid.as_bytes()).into_owned());
    (slim, Some(text))
}

thread_local! {
    static SCAN: RefCell<Option<LexicalFlag>> = const { RefCell::new(None) };
}

/// Restores the scan flag the thread had before [`scan_scope`].
pub(crate) struct ScanScope(Option<LexicalFlag>);

impl Drop for ScanScope {
    fn drop(&mut self) {
        SCAN.with(|scan| *scan.borrow_mut() = self.0.take());
    }
}

/// Token scans this thread starts stop once `flag` is raised, until the scope drops. Only
/// around code that waits on no other work, so no other search's job runs under it.
pub(crate) fn scan_scope(flag: &LexicalFlag) -> ScanScope {
    ScanScope(SCAN.with(|scan| scan.replace(Some(flag.clone()))))
}

/// `analyzer` whose token streams end early once the scan flag of the thread that starts
/// them is raised. A stream cut short reads as a shorter text, so the caller must check
/// the flag before using what it found.
pub(crate) fn cancellable(analyzer: TextAnalyzer) -> TextAnalyzer {
    TextAnalyzer::from(Cancellable(analyzer))
}

/// The registered analyzer `name`, [`cancellable`]: its copy with [`StopOnCancel`] where
/// one is registered (no extra allocation per stream), else wrapped.
pub(crate) fn analyzer(searcher: &Searcher, name: &str) -> Option<TextAnalyzer> {
    let tokenizers = searcher.index().tokenizers();
    match crate::api::search_engine::scan_analyzer_name(name).and_then(|n| tokenizers.get(n)) {
        Some(scan) => Some(scan),
        None => tokenizers.get(name).map(cancellable),
    }
}

/// A filter that ends its token stream like [`cancellable`], with no allocation of its own.
#[derive(Clone)]
pub(crate) struct StopOnCancel;

impl TokenFilter for StopOnCancel {
    type Tokenizer<T: Tokenizer> = StopOnCancelTokenizer<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> StopOnCancelTokenizer<T> {
        StopOnCancelTokenizer(tokenizer)
    }
}

#[derive(Clone)]
pub(crate) struct StopOnCancelTokenizer<T>(T);

impl<T: Tokenizer> Tokenizer for StopOnCancelTokenizer<T> {
    type TokenStream<'a> = CancellableStream<T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        CancellableStream::new(self.0.token_stream(text))
    }
}

#[derive(Clone)]
struct Cancellable(TextAnalyzer);

impl Tokenizer for Cancellable {
    type TokenStream<'a> = CancellableStream<BoxTokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        CancellableStream::new(self.0.token_stream(text))
    }
}

pub(crate) struct CancellableStream<S> {
    inner: S,
    flag: Option<LexicalFlag>,
    seen: u32,
}

impl<S> CancellableStream<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            flag: SCAN.with(|scan| scan.borrow().clone()),
            // Look at the first token too: a page is snippeted as many short streams.
            seen: CHECK_EVERY - 1,
        }
    }
}

impl<S: TokenStream> TokenStream for CancellableStream<S> {
    fn advance(&mut self) -> bool {
        if let Some(flag) = &self.flag {
            self.seen += 1;
            if self.seen == CHECK_EVERY {
                self.seen = 0;
                if flag.check().is_err() {
                    // Stays ended: a later `advance` must not resume the scan.
                    self.seen = CHECK_EVERY - 1;
                    return false;
                }
            }
        }
        self.inner.advance()
    }

    fn token(&self) -> &Token {
        self.inner.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.inner.token_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tantivy::schema::{Schema, STORED, STRING};
    use tantivy::tokenizer::WhitespaceTokenizer;

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn batches_keep_order_and_split_only_past_the_budget() {
        assert_eq!(batches(&[], 10), Vec::<Range<usize>>::new());
        assert_eq!(batches(&[3, 3, 3], 10), [0..3]);
        assert_eq!(batches(&[3, 3, 5, 0, 0], 10), [0..2, 2..5]);
        // An oversized hit is a batch of its own; no hit is ever dropped.
        assert_eq!(batches(&[20, 1, 30], 10), [0..1, 1..2, 2..3]);
        assert_eq!(batches(&[1, 1, 1], 0), [0..1, 1..2, 2..3]);
    }

    #[test]
    fn stored_text_moves_out_and_the_rest_of_the_document_stays() {
        let mut builder = Schema::builder();
        let text = builder.add_text_field("textStored", STORED);
        let notes = builder.add_text_field("notes", STORED);
        let reference = builder.add_text_field("reference", STRING | STORED);
        let id = builder.add_u64_field("id", STORED);
        let line = "שורה ארוכה ".repeat(10_000);
        let mut document = TantivyDocument::new();
        document.add_text(reference, "פרק א");
        document.add_text(text, &line);
        document.add_text(notes, "הערה");
        document.add_u64(id, 7);
        let (slim, moved) = split_stored_text(document.clone(), text, &[text, notes]);
        assert_eq!(moved.as_deref(), Some(line.as_str()));
        assert!(slim.get_first(text).is_none());
        assert!(slim.get_first(notes).is_none());
        assert_eq!(slim.get_first(reference).unwrap().as_str(), Some("פרק א"));
        assert_eq!(slim.get_first(id).unwrap().as_u64(), Some(7));
        assert!(slim.node_data.len() < 100);
        let (same, none) = split_stored_text(slim.clone(), text, &[text]);
        assert!(none.is_none());
        assert_eq!(same.node_data, slim.node_data);
    }

    #[test]
    fn invalid_stored_bytes_are_copied_as_before_without_a_panic() {
        let mut builder = Schema::builder();
        let text = builder.add_text_field("textStored", STORED);
        let id = builder.add_u64_field("id", STORED);
        let mut document = TantivyDocument::new();
        document.add_text(text, "שלום עולם");
        document.add_u64(id, 7);
        let at = document
            .node_data
            .windows("עולם".len())
            .position(|w| w == "עולם".as_bytes())
            .unwrap();
        document.node_data[at + 1] = 0xFF;
        let before = document
            .get_first(text)
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        let (slim, moved) = split_stored_text(document, text, &[text]);
        assert_eq!(moved.unwrap().as_bytes(), before.as_bytes());
        assert!(slim.get_first(text).is_none());
        assert_eq!(slim.get_first(id).unwrap().as_u64(), Some(7));
    }

    #[test]
    fn scans_stop_within_a_check_interval_of_a_cancel_and_stay_stopped() {
        let text = "מילה ".repeat(10 * CHECK_EVERY as usize);
        let mut analyzer = cancellable(TextAnalyzer::from(WhitespaceTokenizer::default()));
        let count = |analyzer: &mut TextAnalyzer, raise_at: Option<(usize, &AtomicBool)>| {
            let mut stream = analyzer.token_stream(&text);
            let mut seen = 0;
            while stream.advance() {
                seen += 1;
                if let Some((_, flag)) = raise_at.filter(|(at, _)| *at == seen) {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            assert!(!stream.advance());
            seen
        };
        let total = 10 * CHECK_EVERY as usize;
        // No scope, or a scope that is never raised: every token.
        assert_eq!(count(&mut analyzer, None), total);
        let raised = Arc::new(AtomicBool::new(false));
        {
            let _scope = scan_scope(&LexicalFlag::shared(&raised));
            assert_eq!(count(&mut analyzer, None), total);
            let seen = count(&mut analyzer, Some((1_500, &raised)));
            assert!(
                (1_500..=1_500 + CHECK_EVERY as usize).contains(&seen),
                "{seen}"
            );
            // A stream started after the cancel yields nothing: pages are many short streams.
            assert_eq!(count(&mut analyzer, None), 0);
        }
        // The scope ended: a raised flag no longer reaches new scans.
        assert_eq!(count(&mut analyzer, None), total);
    }
}
