//! Footnote bodies are indexed in their line, beside its words rather than between them.
//!
//! The body keeps consecutive positions across a note, so its phrases read through the
//! note. Each run of note tokens, its marker included, follows the body [`NOTE_GAP`]
//! positions after it and after the run before: a bounded phrase never joins a note to
//! the body or to another note, while an unbounded window still spans the whole line.
//! Snippet painting applies the same positions (see `phrase_occurrences_in_scope`).

use std::ops::Range;

use tantivy::schema::Field;
use tantivy::tokenizer::{PreTokenizedString, TextAnalyzer, Token};
use tantivy::TantivyDocument;

use crate::bold_text::contains;
use crate::cross_line::LineEdges;
use crate::note_spans::NoteSpans;

/// Far more positions than any bounded phrase gap allows.
pub(crate) const NOTE_GAP: u32 = 1 << 16;

/// The indexed position of each position the analyzer assigns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NotePositions(Vec<u32>);

impl NotePositions {
    /// `None` when no token lies inside `notes`, ordered byte ranges of the analyzed text.
    pub(crate) fn of_tokens(tokens: &[Token], notes: &[Range<usize>]) -> Option<Self> {
        if notes.is_empty() {
            return None;
        }
        // Tokens sharing a position (quote-free twins, paired readings) share its side.
        let mut in_note: Vec<bool> = Vec::new();
        for token in tokens {
            if token.position >= in_note.len() {
                in_note.resize(token.position + 1, false);
                in_note[token.position] = contains(notes, token.offset_from, token.offset_to);
            }
        }
        if !in_note.contains(&true) {
            return None;
        }
        let mut next_body = 0u64;
        let mut next_note = in_note.iter().filter(|&&note| !note).count() as u64;
        let mut previous = false;
        let mut positions = Vec::with_capacity(in_note.len());
        for &note in &in_note {
            let next = if note {
                if !previous {
                    next_note += u64::from(NOTE_GAP);
                }
                &mut next_note
            } else {
                &mut next_body
            };
            positions.push(u32::try_from(*next).ok()?);
            *next += 1;
            previous = note;
        }
        // Tantivy adds token lengths and value gaps to these positions.
        (next_note < u64::from(u32::MAX / 2)).then_some(Self(positions))
    }

    pub(crate) fn get(&self, position: usize) -> usize {
        self.0.get(position).map_or(position, |&at| at as usize)
    }

    /// Moves `tokens` to their indexed positions, in the order postings record them.
    pub(crate) fn apply(&self, tokens: &mut [Token]) {
        for token in tokens.iter_mut() {
            token.position = self.get(token.position);
        }
        tokens.sort_by_key(|token| token.position);
    }
}

/// `notes` cut to `window` of their text, measured from the window's start.
pub(crate) fn within(notes: &[Range<usize>], window: Range<usize>) -> Vec<Range<usize>> {
    notes
        .iter()
        .filter(|note| note.start < window.end && window.start < note.end)
        .map(|note| {
            note.start.max(window.start) - window.start..note.end.min(window.end) - window.start
        })
        .collect()
}

fn tokens(analyzer: &mut TextAnalyzer, text: &str) -> Vec<Token> {
    let mut stream = analyzer.token_stream(text);
    let mut out = Vec::new();
    while stream.advance() {
        out.push(stream.token().clone());
    }
    out
}

/// The analyzers of `text` and `textVocalized`.
#[derive(Clone)]
pub(crate) struct Indexer {
    plain: TextAnalyzer,
    vocalized: TextAnalyzer,
}

impl Indexer {
    pub(crate) fn new(plain: TextAnalyzer, vocalized: TextAnalyzer) -> Self {
        Self { plain, vocalized }
    }

    pub(crate) fn prepare(
        &mut self,
        notes: &NoteSpans,
        plain: &str,
        vocalized: Option<&str>,
    ) -> Prepared {
        Prepared {
            plain: field(&mut self.plain, plain, &notes.ranges(plain, false)),
            vocalized: vocalized
                .and_then(|text| field(&mut self.vocalized, text, &notes.ranges(text, true))),
        }
    }
}

fn field(
    analyzer: &mut TextAnalyzer,
    text: &str,
    notes: &[Range<usize>],
) -> Option<(PreTokenizedString, NotePositions)> {
    if notes.is_empty() {
        return None;
    }
    let mut tokens = tokens(analyzer, text);
    let positions = NotePositions::of_tokens(&tokens, notes)?;
    positions.apply(&mut tokens);
    let text = text.to_owned();
    Some((PreTokenizedString { text, tokens }, positions))
}

/// A line's text fields; a line without notes is tokenized by the fields as before.
#[derive(Default)]
pub(crate) struct Prepared {
    plain: Option<(PreTokenizedString, NotePositions)>,
    vocalized: Option<(PreTokenizedString, NotePositions)>,
}

impl Prepared {
    pub(crate) fn plain_positions(&self) -> Option<&NotePositions> {
        self.plain.as_ref().map(|(_, positions)| positions)
    }

    pub(crate) fn vocalized_positions(&self) -> Option<&NotePositions> {
        self.vocalized.as_ref().map(|(_, positions)| positions)
    }

    pub(crate) fn reposition_edges(&self, edges: Option<&mut LineEdges>) {
        if let (Some(positions), Some(edges)) = (self.plain_positions(), edges) {
            edges.first = positions.get(edges.first as usize) as u32;
            edges.last = positions.get(edges.last as usize) as u32;
        }
    }

    pub(crate) fn add(
        self,
        document: &mut TantivyDocument,
        (text_f, vocalized_f): (Field, Field),
        plain: &str,
        vocalized: Option<&str>,
    ) {
        match self.plain {
            Some((tokens, _)) => document.add_pre_tokenized_text(text_f, tokens),
            None => document.add_text(text_f, plain),
        }
        if let Some(vocalized) = vocalized {
            match self.vocalized {
                Some((tokens, _)) => document.add_pre_tokenized_text(vocalized_f, tokens),
                None => document.add_text(vocalized_f, vocalized),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hebrew_tokenizer::HebrewTokenizer;

    fn analyzer() -> TextAnalyzer {
        TextAnalyzer::builder(HebrewTokenizer::default()).build()
    }

    fn positions(text: &str, notes: &[&str]) -> Vec<(String, usize)> {
        let notes: Vec<_> = notes
            .iter()
            .map(|note| {
                let at = text.find(note).unwrap();
                at..at + note.len()
            })
            .collect();
        let mut tokens = tokens(&mut analyzer(), text);
        if let Some(positions) = NotePositions::of_tokens(&tokens, &notes) {
            positions.apply(&mut tokens);
        }
        tokens
            .into_iter()
            .map(|token| (token.text, token.position))
            .collect()
    }

    #[test]
    fn body_stays_consecutive_and_each_note_follows_it_apart() {
        let gap = NOTE_GAP as usize;
        let expected = [
            ("א", 0),
            ("ג", 1),
            ("ה", 2),
            ("1", 3 + gap),
            ("ב", 4 + gap),
            ("2", 5 + 2 * gap),
            ("ד", 6 + 2 * gap),
        ]
        .map(|(text, position)| (text.to_string(), position));
        assert_eq!(positions("א 1 ב. ג 2 ד ה", &["1 ב", "2 ד"]), expected);
    }

    #[test]
    fn a_line_without_note_tokens_keeps_the_analyzer_positions() {
        let line = tokens(&mut analyzer(), "א ב. ");
        assert_eq!(NotePositions::of_tokens(&line, &[]), None);
        assert_eq!(NotePositions::of_tokens(&line, &[5..7]), None);
        assert!(NotePositions::of_tokens(&line, &[3..5]).is_some());
    }
}
