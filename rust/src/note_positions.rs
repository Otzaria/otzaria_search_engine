//! A line's footnotes are indexed after its words, [`NOTE_GAP`] positions apart, so the
//! body's phrases read through them; snippet painting applies the same positions.

use std::borrow::Cow;
use std::ops::Range;

use tantivy::columnar::Column;
use tantivy::schema::Field;
use tantivy::tokenizer::{PreTokenizedString, TextAnalyzer, Token};
use tantivy::{DocId, SegmentReader, TantivyDocument};

use crate::bold_text::contains;
use crate::note_spans::NoteSpans;

/// Keeps ordinary bounded phrases apart; explicit boundaries enforce larger gaps.
pub(crate) const NOTE_GAP: u32 = 1 << 16;

/// Positions plus the start of each contiguous note/marker domain.
pub(crate) struct PositionedTokens {
    pub(crate) tokens: Vec<Token>,
    pub(crate) boundaries: Vec<u32>,
}

// `lineLast` already supports multiple u64 values. Its first value remains the
// cross-line anchor (or 0); tagged values after it carry note domains without
// changing the schema, public term dictionaries, field norms or stored text.
const PLAIN_TAG: u64 = 1 << 32;
const VOCALIZED_TAG: u64 = 2 << 32;

pub(crate) fn read_boundaries(
    values: impl Iterator<Item = u64>,
    vocalized: bool,
    out: &mut Vec<u32>,
) {
    out.clear();
    let tag = if vocalized { VOCALIZED_TAG } else { PLAIN_TAG };
    out.extend(
        values
            .skip(1) // The first value is always the legacy cross-line anchor.
            .filter(|value| value & !u64::from(u32::MAX) == tag)
            .map(|value| value as u32),
    );
}

pub(crate) fn same_domain(boundaries: &[u32], first: usize, last: usize) -> bool {
    boundaries.partition_point(|&start| start as usize <= first)
        == boundaries.partition_point(|&start| start as usize <= last)
}

/// Opened only for ordered gaps large enough to cross the artificial gap.
pub(crate) struct BoundaryReader {
    column: Column<u64>,
    vocalized: bool,
}

impl BoundaryReader {
    pub(crate) fn open(reader: &SegmentReader, field: Field) -> tantivy::Result<Option<Self>> {
        if reader
            .schema()
            .get_field(crate::cross_line::LINE_LAST_FIELD)
            .is_err()
        {
            return Ok(None);
        }
        Ok(Some(Self {
            column: reader
                .fast_fields()
                .u64(crate::cross_line::LINE_LAST_FIELD)?,
            vocalized: crate::bold_text::is_vocalized_field(reader.schema(), field),
        }))
    }

    pub(crate) fn read(&self, doc: DocId, out: &mut Vec<u32>) {
        read_boundaries(self.column.values_for_doc(doc), self.vocalized, out);
    }
}

/// The tokens of `text` at their indexed positions, ordered as postings record them; `None`
/// when the ordered `notes` ranges contain no tokenizer positions. Each note and
/// body piece is analyzed apart, so a note glued to a word never forms one token with it.
pub(crate) fn note_tokens(
    analyzer: &mut TextAnalyzer,
    text: &str,
    notes: &[Range<usize>],
) -> Option<PositionedTokens> {
    note_tokens_where(analyzer, text, notes, |_| true)
}

/// [`note_tokens`] keeping only the tokens `keep` accepts; positions and boundaries are
/// those of all tokens, so a scan for a few words never holds the whole line's tokens.
pub(crate) fn note_tokens_where(
    analyzer: &mut TextAnalyzer,
    text: &str,
    notes: &[Range<usize>],
    mut keep: impl FnMut(&Token) -> bool,
) -> Option<PositionedTokens> {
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
    let mut note_tokens = Vec::new();
    let mut next_body = 0u64;
    let mut next_note = 0u64;
    let mut boundaries = Vec::new();
    let mut previous_note = false;
    for piece in cuts.windows(2) {
        let (start, end) = (piece[0], piece[1]);
        let note = contains(notes, start, end);
        let base = if note {
            next_note
                + if previous_note {
                    0
                } else {
                    u64::from(NOTE_GAP)
                }
        } else {
            next_body
        };
        // Tantivy adds token lengths and value gaps to these positions.
        if base >= u64::from(u32::MAX / 2) {
            return None;
        }
        let mut stream = analyzer.token_stream(&text[start..end]);
        while stream.advance() {
            if !keep(stream.token()) {
                continue;
            }
            let mut token = stream.token().clone();
            token.offset_from += start;
            token.offset_to += start;
            token.position += base as usize;
            if note {
                note_tokens.push(token);
            } else {
                tokens.push(token);
            }
        }
        // These registered analyzers retain the last raw token on exhaustion,
        // including tokens consumed by RemoveLongFilter. Its position counts
        // even when the whole piece, or its trailing words, were filtered out.
        let last = stream.token();
        if last.offset_to > 0 {
            let next = base + last.position as u64 + 1;
            if note {
                if !previous_note {
                    boundaries.push(base as u32);
                }
                next_note = next;
            } else {
                next_body = next;
            }
            previous_note = note;
        }
    }
    if boundaries.is_empty() || next_body + next_note >= u64::from(u32::MAX / 2) {
        return None;
    }
    // Body and note streams are each already position-ordered. Append the notes
    // after the body in linear time, without a per-position remapping vector.
    for token in &mut note_tokens {
        token.position += next_body as usize;
    }
    for boundary in &mut boundaries {
        *boundary += next_body as u32;
    }
    tokens.extend(note_tokens);
    Some(PositionedTokens { tokens, boundaries })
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
    last_field: Field,
}

impl Indexer {
    pub(crate) fn new(plain: TextAnalyzer, vocalized: TextAnalyzer, last_field: Field) -> Self {
        Self {
            plain,
            vocalized,
            last_field,
        }
    }

    pub(crate) fn prepare(
        &mut self,
        notes: &NoteSpans,
        plain: &str,
        vocalized: Option<&str>,
    ) -> Prepared {
        let plain = field(&mut self.plain, plain, &notes.ranges(plain, false));
        let vocalized =
            vocalized.and_then(|text| field(&mut self.vocalized, text, &notes.ranges(text, true)));
        Prepared {
            last_field: (plain.is_some() || vocalized.is_some()).then_some(self.last_field),
            plain,
            vocalized,
        }
    }
}

fn field(
    analyzer: &mut TextAnalyzer,
    text: &str,
    notes: &[Range<usize>],
) -> Option<(PreTokenizedString, Vec<u32>)> {
    let positioned = note_tokens(analyzer, text, notes)?;
    let boundaries = positioned.boundaries;
    let tokens = positioned.tokens;
    let text = text.to_owned();
    Some((PreTokenizedString { text, tokens }, boundaries))
}

/// A line's text fields; a line without notes is tokenized by the fields as before.
#[derive(Default)]
pub(crate) struct Prepared {
    last_field: Option<Field>,
    plain: Option<(PreTokenizedString, Vec<u32>)>,
    vocalized: Option<(PreTokenizedString, Vec<u32>)>,
}

impl Prepared {
    pub(crate) fn plain_tokens(&self) -> Option<&PreTokenizedString> {
        self.plain.as_ref().map(|(tokens, _)| tokens)
    }

    pub(crate) fn vocalized_tokens(&self) -> Option<&PreTokenizedString> {
        self.vocalized.as_ref().map(|(tokens, _)| tokens)
    }

    pub(crate) fn add(
        self,
        document: &mut TantivyDocument,
        (text_f, vocalized_f): (Field, Field),
        plain: &str,
        vocalized: Option<&str>,
    ) {
        if let Some(last_field) = self.last_field {
            let mut anchored = document.get_first(last_field).is_some();
            for (prepared, tag) in [(&self.plain, PLAIN_TAG), (&self.vocalized, VOCALIZED_TAG)] {
                if let Some((_, boundaries)) = prepared {
                    for &boundary in boundaries {
                        if !anchored {
                            document.add_u64(last_field, 0);
                            anchored = true;
                        }
                        document.add_u64(last_field, tag | u64::from(boundary));
                    }
                }
            }
        }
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
            .tokens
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
    fn filtered_tails_and_empty_pieces_keep_raw_position_counts() {
        use tantivy::tokenizer::RemoveLongFilter;
        let mut analyzer = TextAnalyzer::builder(HebrewTokenizer::default())
            .filter(RemoveLongFilter::limit(8))
            .build();
        for text in ["a toolongword note b", "toolongword note b"] {
            let at = text.find("note").unwrap();
            let positioned =
                note_tokens(&mut analyzer, text, std::slice::from_ref(&(at..at + 4))).unwrap();
            let b = positioned
                .tokens
                .iter()
                .find(|token| token.text == "b")
                .unwrap();
            assert_eq!(b.position, if text.starts_with("a ") { 2 } else { 1 });
        }
        // A note whose sole token is filtered still contributes no body position.
        let text = "a toolongword b";
        let positioned = note_tokens(&mut analyzer, text, std::slice::from_ref(&(2..13))).unwrap();
        assert_eq!(
            positioned
                .tokens
                .iter()
                .map(|token| token.position)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(note_tokens(&mut analyzer, "a ... b", std::slice::from_ref(&(2..5))).is_none());
    }

    #[test]
    fn kept_tokens_are_the_matching_subset_of_all_tokens() {
        let text = "א ב ג הערה ד ב ה ב";
        let at = text.find("הערה ד").unwrap();
        let notes = std::slice::from_ref(&(at..at + "הערה ד".len())).to_vec();
        let all = note_tokens(&mut analyzer(), text, &notes).unwrap();
        let kept = note_tokens_where(&mut analyzer(), text, &notes, |t| t.text == "ב").unwrap();
        let view = |tokens: &[Token]| {
            tokens
                .iter()
                .map(|t| (t.text.clone(), t.position, t.offset_from, t.offset_to))
                .collect::<Vec<_>>()
        };
        let expected: Vec<_> = all.tokens.into_iter().filter(|t| t.text == "ב").collect();
        assert_eq!(expected.len(), 3);
        assert_eq!(view(&kept.tokens), view(&expected));
        assert_eq!(kept.boundaries, all.boundaries);
    }

    #[test]
    fn domain_payload_keeps_renderings_and_legacy_anchor_separate() {
        let values = [
            5,
            PLAIN_TAG | 70_000,
            PLAIN_TAG | 140_000,
            VOCALIZED_TAG | 80_000,
        ];
        let mut boundaries = Vec::new();
        read_boundaries(values.into_iter(), false, &mut boundaries);
        assert_eq!(boundaries, [70_000, 140_000]);
        read_boundaries(values.into_iter(), true, &mut boundaries);
        assert_eq!(boundaries, [80_000]);
        read_boundaries([5].into_iter(), false, &mut boundaries);
        assert!(boundaries.is_empty());
    }

    #[test]
    fn a_line_without_note_tokens_keeps_the_analyzer_positions() {
        assert!(note_tokens(&mut analyzer(), "א ב", &[]).is_none());
        let after = 5..7;
        assert!(note_tokens(&mut analyzer(), "א ב. ", std::slice::from_ref(&after)).is_none());
    }
}
