//! A line's footnotes are indexed after its words, [`NOTE_GAP`] positions apart, so the
//! body's phrases read through them; snippet painting applies the same positions.

use std::borrow::Cow;
use std::ops::Range;

use tantivy::schema::Field;
use tantivy::tokenizer::{PreTokenizedString, TextAnalyzer, Token};
use tantivy::TantivyDocument;

use crate::bold_text::contains;
use crate::note_spans::NoteSpans;

/// Far more positions than any bounded phrase gap allows.
pub(crate) const NOTE_GAP: u32 = 1 << 16;

/// The indexed position of each token, by its byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NotePositions(Vec<(Range<usize>, usize)>);

impl NotePositions {
    fn of(tokens: &[Token]) -> Self {
        let mut at: Vec<_> = tokens
            .iter()
            .map(|token| (token.offset_from..token.offset_to, token.position))
            .collect();
        at.sort_by_key(|(range, _)| range.start);
        Self(at)
    }

    /// Moves tokens of the same text, analyzed whole, to the positions of the words they start in.
    pub(crate) fn apply(&self, tokens: &mut [Token]) {
        for token in tokens.iter_mut() {
            let at = self
                .0
                .partition_point(|(range, _)| range.end <= token.offset_from);
            if let Some((range, position)) = self.0.get(at) {
                if range.start <= token.offset_from {
                    token.position = *position;
                }
            }
        }
        tokens.sort_by_key(|token| token.position);
    }
}

/// The tokens of `text` at their indexed positions, ordered as postings record them; `None`
/// when none lies in `notes`, its ordered byte ranges. Each note and body piece is analyzed
/// apart, so a note glued to a word never forms one token with it.
pub(crate) fn note_tokens(
    analyzer: &mut TextAnalyzer,
    text: &str,
    notes: &[Range<usize>],
) -> Option<Vec<Token>> {
    if notes.is_empty() {
        return None;
    }
    let mut cuts: Vec<usize> = notes
        .iter()
        .flat_map(|note| [note.start, note.end])
        .chain([0, text.len()])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    let mut tokens = Vec::new();
    let mut in_note: Vec<bool> = Vec::new();
    for piece in cuts.windows(2) {
        let (start, end) = (piece[0], piece[1]);
        let note = contains(notes, start, end);
        let base = in_note.len();
        let mut stream = analyzer.token_stream(&text[start..end]);
        while stream.advance() {
            let mut token = stream.token().clone();
            token.offset_from += start;
            token.offset_to += start;
            token.position += base;
            // Tokens sharing a position (quote-free twins, paired readings) share its side.
            if token.position >= in_note.len() {
                in_note.resize(token.position + 1, note);
            }
            tokens.push(token);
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
        positions.push(*next as usize);
        *next += 1;
        previous = note;
    }
    // Tantivy adds token lengths and value gaps to these positions.
    if next_note >= u64::from(u32::MAX / 2) {
        return None;
    }
    for token in &mut tokens {
        token.position = positions[token.position];
    }
    tokens.sort_by_key(|token| token.position);
    Some(tokens)
}

/// `text` with its notes blanked out: the body whose first and last words a line's edges are.
/// Byte offsets stay, and the body words keep the positions the index gives them.
pub(crate) fn body_text<'a>(text: &'a str, notes: Option<&NoteSpans>) -> Cow<'a, str> {
    let ranges = notes
        .map(|notes| notes.ranges(text, false))
        .unwrap_or_default();
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut body = String::with_capacity(text.len());
    let mut at = 0;
    for range in ranges {
        body.push_str(&text[at..range.start]);
        body.extend(std::iter::repeat_n(' ', range.len()));
        at = range.end;
    }
    body.push_str(&text[at..]);
    Cow::Owned(body)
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
    let tokens = note_tokens(analyzer, text, notes)?;
    let positions = NotePositions::of(&tokens);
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
        note_tokens(&mut analyzer(), text, &notes)
            .unwrap()
            .into_iter()
            .map(|token| (token.text, token.position))
            .collect()
    }

    fn pairs<const N: usize>(expected: [(&str, usize); N]) -> Vec<(String, usize)> {
        expected
            .map(|(text, position)| (text.to_string(), position))
            .to_vec()
    }

    #[test]
    fn body_stays_consecutive_and_each_note_follows_it_apart() {
        let gap = NOTE_GAP as usize;
        assert_eq!(
            positions("א 1 ב. ג 2 ד ה", &["1 ב", "2 ד"]),
            pairs([
                ("א", 0),
                ("ג", 1),
                ("ה", 2),
                ("1", 3 + gap),
                ("ב", 4 + gap),
                ("2", 5 + 2 * gap),
                ("ד", 6 + 2 * gap),
            ])
        );
    }

    #[test]
    fn a_note_glued_to_a_word_stays_apart_from_it() {
        let gap = NOTE_GAP as usize;
        assert_eq!(
            positions("א בג ד", &["ב"]),
            pairs([("א", 0), ("ג", 1), ("ד", 2), ("ב", 3 + gap)])
        );
    }

    #[test]
    fn a_line_without_note_tokens_keeps_the_analyzer_positions() {
        assert_eq!(note_tokens(&mut analyzer(), "א ב", &[]), None);
        let after = 5..7;
        assert_eq!(
            note_tokens(&mut analyzer(), "א ב. ", std::slice::from_ref(&after)),
            None
        );
    }
}
