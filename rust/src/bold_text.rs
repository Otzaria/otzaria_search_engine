//! Source emphasis for lexical searches. Reader font preferences are not source markup.
//!
//! The bold field keeps a subset of the ordinary analyzer's tokens, with their original
//! positions and offsets. Removing unbold words must never join two bold passages into
//! an exact phrase. Book ingestion carries bounded markup state across source lines,
//! preserving each line's offsets; standalone documents have independent markup scope.

use crate::hebrew_query::{
    fold_presentation_form, for_each_html_stripped_piece_at, is_attached_mark,
};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use tantivy::schema::{Field, Schema, Value};
use tantivy::tokenizer::{PreTokenizedString, TextAnalyzer, TokenStream};
use tantivy::TantivyDocument;

pub(crate) const TEXT_FIELD: &str = "textBold";
pub(crate) const VOCALIZED_FIELD: &str = "textBoldVocalized";
pub(crate) const SPANS_FIELD: &str = "boldSpans";
pub(crate) const EDGE_FIELD: &str = "lineEdgeBold";

pub(crate) fn is_bold_field(schema: &Schema, field: Field) -> bool {
    matches!(
        schema.get_field_entry(field).name(),
        TEXT_FIELD | VOCALIZED_FIELD
    )
}

pub(crate) fn is_vocalized_field(schema: &Schema, field: Field) -> bool {
    matches!(
        schema.get_field_entry(field).name(),
        "textVocalized" | VOCALIZED_FIELD
    )
}

pub(crate) fn contains(ranges: &[Range<usize>], from: usize, to: usize) -> bool {
    let at = ranges.partition_point(|range| range.end <= from);
    ranges
        .get(at)
        .is_some_and(|range| range.start <= from && to <= range.end)
}

/// Emphasized ranges in the reader's original HTML, measured in UTF-16 units.
/// Adjacent emphasized text may have whitespace or markup between it, but an
/// ordinary visible character always interrupts the range.
pub(crate) fn source_utf16_ranges(raw: &str) -> Vec<Range<usize>> {
    let source = raw_bold_ranges(raw);
    source_utf16_ranges_from(raw, &source)
}

pub(crate) fn source_utf16_ranges_from(raw: &str, source: &[Range<usize>]) -> Vec<Range<usize>> {
    if source.is_empty() {
        return Vec::new();
    }
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut previous_bold = false;
    for_each_html_stripped_piece_at(raw, |range, piece| {
        let original = raw.get(range.clone()) == Some(piece);
        for (offset, character) in piece.char_indices() {
            if character.is_whitespace() {
                continue;
            }
            let start = range.start + if original { offset } else { 0 };
            let end = if original {
                start + character.len_utf8()
            } else {
                range.end
            };
            if is_attached_mark(character) {
                if previous_bold {
                    ranges
                        .last_mut()
                        .expect("previous emphasized character")
                        .end = end;
                }
                continue;
            }
            let bold = contains(source, start, end);
            if bold {
                if previous_bold {
                    ranges
                        .last_mut()
                        .expect("previous emphasized character")
                        .end = end;
                } else {
                    ranges.push(start..end);
                }
            }
            previous_bold = bold;
        }
    });
    let mut byte = 0;
    let mut units = 0;
    ranges
        .into_iter()
        .map(|range| {
            units += raw[byte..range.start].encode_utf16().count();
            let start = units;
            units += raw[range.clone()].encode_utf16().count();
            byte = range.end;
            start..units
        })
        .collect()
}

pub(crate) fn sliced(
    ranges: &[Range<usize>],
    slice: Range<usize>,
    offset: usize,
) -> Vec<Range<usize>> {
    ranges
        .iter()
        .filter_map(|range| {
            let start = range.start.max(slice.start);
            let end = range.end.min(slice.end);
            (start < end).then(|| start - slice.start + offset..end - slice.start + offset)
        })
        .collect()
}

/// השדות קיימים רק בסכמה שנבנתה מחדש עם נתוני העיצוב. פתיחת אינדקס ישן
/// לכתיבה אינה יוצרת אותם ואינה מציגה תמיכה חלקית בסינון.
#[derive(Clone)]
pub(crate) struct Indexer {
    plain: Field,
    vocalized: Field,
    spans: Field,
    edge: Field,
    plain_analyzer: TextAnalyzer,
    vocalized_analyzer: TextAnalyzer,
}

pub(crate) struct Prepared {
    plain: Option<PreTokenizedString>,
    vocalized: Option<PreTokenizedString>,
    spans: String,
}

impl Prepared {
    /// Gives the bold words the positions their line's text has around its notes.
    pub(crate) fn reposition(&mut self, notes: &crate::note_positions::Prepared) {
        if notes.plain_tokens().is_none() && notes.vocalized_tokens().is_none() {
            return;
        }
        // Use the same split tokens as the full field: a note glued to a body
        // word may have been one token when the bold text was analyzed whole.
        let spans = BoldSpans::decode(Some(&self.spans));
        if let Some(plain) = notes.plain_tokens() {
            self.plain = spans.positioned_tokens(plain, false);
        }
        if let Some(vocalized) = notes.vocalized_tokens() {
            self.vocalized = spans.positioned_tokens(vocalized, true);
        }
    }
}

impl Indexer {
    pub(crate) fn new(
        schema: &Schema,
        plain_analyzer: TextAnalyzer,
        vocalized_analyzer: TextAnalyzer,
    ) -> Option<Self> {
        Some(Self {
            plain: schema.get_field(TEXT_FIELD).ok()?,
            vocalized: schema.get_field(VOCALIZED_FIELD).ok()?,
            spans: schema.get_field(SPANS_FIELD).ok()?,
            edge: schema.get_field(EDGE_FIELD).ok()?,
            plain_analyzer,
            vocalized_analyzer,
        })
    }

    pub(crate) fn prepare(
        &mut self,
        raw: &str,
        raw_vocalized: &str,
        plain: &str,
        vocalized: Option<&str>,
    ) -> Option<Prepared> {
        let spans = BoldSpans::from_renderings(raw, raw_vocalized, plain, vocalized);
        self.prepare_spans(spans, plain, vocalized)
    }

    pub(crate) fn prepare_source_line(
        &mut self,
        raw: &str,
        ranges: &[Range<usize>],
        plain: &str,
        vocalized: Option<&str>,
    ) -> Option<Prepared> {
        self.prepare_spans(
            BoldSpans::from_ranges(raw, ranges, plain, vocalized),
            plain,
            vocalized,
        )
    }

    fn prepare_spans(
        &mut self,
        spans: BoldSpans,
        plain: &str,
        vocalized: Option<&str>,
    ) -> Option<Prepared> {
        let encoded = spans.encode()?;
        Some(Prepared {
            plain: spans.tokenize(plain, false, &mut self.plain_analyzer),
            vocalized: vocalized
                .and_then(|text| spans.tokenize(text, true, &mut self.vocalized_analyzer)),
            spans: encoded,
        })
    }

    pub(crate) fn add(
        &self,
        document: &mut TantivyDocument,
        prepared: Prepared,
        edges: Option<&crate::cross_line::LineEdges>,
    ) {
        if let Some(plain) = prepared.plain {
            // גבולות השורה נשארים של הטקסט המלא. רק מילת קצה מודגשת רשאית
            // לשמש מועמדת למעבר שורה; טקסט רגיל אינו מתקצר ואינו נעלם מהמרחק.
            if let Some(edges) = edges {
                for token in &plain.tokens {
                    if token.position == edges.first as usize {
                        document.add_text(self.edge, format!("<{}", token.text));
                    }
                    if token.position == edges.last as usize {
                        document.add_text(self.edge, format!(">{}", token.text));
                    }
                }
            }
            document.add_pre_tokenized_text(self.plain, plain);
        }
        if let Some(vocalized) = prepared.vocalized {
            document.add_pre_tokenized_text(self.vocalized, vocalized);
        }
        document.add_text(self.spans, prepared.spans);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rendering {
    crc: u32,
    ranges: Vec<Range<usize>>,
}

impl Rendering {
    fn checked(&self, text: &str) -> &[Range<usize>] {
        let mut end = 0;
        if self.crc != crc32fast::hash(text.as_bytes())
            || !self.ranges.iter().all(|range| {
                let valid = end <= range.start
                    && range.start < range.end
                    && range.end <= text.len()
                    && text.is_char_boundary(range.start)
                    && text.is_char_boundary(range.end);
                end = range.end;
                valid
            })
        {
            return &[];
        }
        &self.ranges
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoldSpans {
    plain: Rendering,
    vocalized: Option<Rendering>,
}

impl BoldSpans {
    pub(crate) fn from_document(schema: &Schema, document: &TantivyDocument) -> Self {
        Self::decode(
            schema
                .get_field(SPANS_FIELD)
                .ok()
                .and_then(|field| document.get_first(field))
                .and_then(|value| value.as_str()),
        )
    }
    pub(crate) fn from_html(raw: &str, plain: &str, vocalized: Option<&str>) -> Self {
        let ranges = raw_bold_ranges(raw);
        Self::from_ranges(raw, &ranges, plain, vocalized)
    }

    fn from_ranges(
        raw: &str,
        ranges: &[Range<usize>],
        plain: &str,
        vocalized: Option<&str>,
    ) -> Self {
        if ranges.is_empty() {
            return Self::default();
        }
        Self {
            plain: project(raw, ranges, plain, true),
            vocalized: vocalized.map(|text| project(raw, ranges, text, false)),
        }
    }

    pub(crate) fn from_renderings(
        raw: &str,
        raw_vocalized: &str,
        plain: &str,
        vocalized: Option<&str>,
    ) -> Self {
        if raw == raw_vocalized {
            return Self::from_html(raw, plain, vocalized);
        }
        let ranges = raw_bold_ranges(raw);
        Self {
            plain: project(raw, &ranges, plain, true),
            vocalized: vocalized.map(|text| {
                let ranges = raw_bold_ranges(raw_vocalized);
                project(raw_vocalized, &ranges, text, false)
            }),
        }
    }

    pub(crate) fn ranges(&self, text: &str, vocalized: bool) -> &[Range<usize>] {
        if vocalized {
            self.vocalized
                .as_ref()
                .map_or(&[], |value| value.checked(text))
        } else {
            self.plain.checked(text)
        }
    }

    /// מסלול regex מחזיר היסטי UTF-16 לגשר. ההמרה נעשית על הטקסט המלא,
    /// בלי לשנות עוגנים או לחבר מקטעים לפני ביצוע הביטוי הרגולרי.
    pub(crate) fn utf16_ranges(&self, text: &str) -> Vec<Range<u32>> {
        let mut allowed = Vec::new();
        let mut byte = 0;
        let mut units = 0usize;
        for range in self.ranges(text, false) {
            units += text[byte..range.start].encode_utf16().count();
            let start = units;
            units += text[range.clone()].encode_utf16().count();
            let (Ok(start), Ok(end)) = (u32::try_from(start), u32::try_from(units)) else {
                return Vec::new();
            };
            allowed.push(start..end);
            byte = range.end;
        }
        allowed
    }

    fn positioned_tokens(
        &self,
        positioned: &PreTokenizedString,
        vocalized: bool,
    ) -> Option<PreTokenizedString> {
        let ranges = self.ranges(&positioned.text, vocalized);
        let tokens: Vec<_> = positioned
            .tokens
            .iter()
            .filter(|token| contains(ranges, token.offset_from, token.offset_to))
            .cloned()
            .collect();
        (!tokens.is_empty()).then(|| PreTokenizedString {
            text: positioned.text.clone(),
            tokens,
        })
    }

    pub(crate) fn tokenize(
        &self,
        text: &str,
        vocalized: bool,
        analyzer: &mut TextAnalyzer,
    ) -> Option<PreTokenizedString> {
        let ranges = self.ranges(text, vocalized);
        if ranges.is_empty() {
            return None;
        }
        let mut tokens = Vec::new();
        let mut stream = analyzer.token_stream(text);
        while stream.advance() {
            let token = stream.token();
            // Synonyms can share a position without monotonically increasing offsets.
            if contains(ranges, token.offset_from, token.offset_to) {
                tokens.push(token.clone());
            }
        }
        (!tokens.is_empty()).then(|| PreTokenizedString {
            text: text.to_owned(),
            tokens,
        })
    }

    pub(crate) fn encode(&self) -> Option<String> {
        (!self.plain.ranges.is_empty()
            || self
                .vocalized
                .as_ref()
                .is_some_and(|value| !value.ranges.is_empty()))
        .then(|| serde_json::to_string(self).expect("serializable emphasis ranges"))
    }

    pub(crate) fn decode(value: Option<&str>) -> Self {
        value
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct Projection {
    text: String,
    ranges: Vec<Range<usize>>,
    pending_space: bool,
    previous_bold: bool,
}

impl Projection {
    fn push(&mut self, character: char, bold: bool) {
        if is_attached_mark(character) && !self.pending_space {
            // A combining mark belongs to its preceding letter. Its own span's
            // weight must not disagree between plain/vocalized/display matching.
            self.emit(character, self.previous_bold);
            return;
        }
        if character.is_whitespace() {
            self.pending_space |= !self.text.is_empty();
            return;
        }
        if self.pending_space {
            self.emit(' ', self.previous_bold && bold);
            self.pending_space = false;
        }
        self.emit(character, bold);
    }

    fn emit(&mut self, character: char, bold: bool) {
        let start = self.text.len();
        self.text.push(character);
        if bold {
            if self.previous_bold && self.ranges.last().is_some_and(|range| range.end == start) {
                self.ranges.last_mut().expect("checked range").end = self.text.len();
            } else {
                self.ranges.push(start..self.text.len());
            }
        }
        self.previous_bold = bold;
    }
}

fn project(raw: &str, ranges: &[Range<usize>], expected: &str, strip_marks: bool) -> Rendering {
    if ranges.is_empty() {
        return Rendering::default();
    }
    let mut out = Projection::default();
    let mut next = 0;
    for_each_html_stripped_piece_at(raw, |range, piece| {
        let original = raw.get(range.clone()) == Some(piece);
        for (index, character) in piece.char_indices() {
            let offset = range.start + if original { index } else { 0 };
            while ranges.get(next).is_some_and(|range| range.end <= offset) {
                next += 1;
            }
            let bold = ranges.get(next).is_some_and(|range| range.start <= offset);
            let mut emit = |character| {
                if !(strip_marks && is_attached_mark(character)) {
                    out.push(character, bold);
                }
            };
            match fold_presentation_form(character) {
                Some(folded) => folded.chars().for_each(emit),
                None => emit(character),
            }
        }
    });
    Rendering {
        crc: crc32fast::hash(expected.as_bytes()),
        ranges: if out.text == expected {
            out.ranges
        } else {
            Vec::new()
        },
    }
}

struct Element {
    name: String,
    weight: u16,
    hidden: bool,
}

fn is_heading(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 2 && bytes[0].eq_ignore_ascii_case(&b'h') && (b'1'..=b'6').contains(&bytes[1])
}

fn is_void(name: &str) -> bool {
    [
        "br", "hr", "img", "input", "meta", "link", "wbr", "area", "base", "embed", "param",
        "source", "track", "col",
    ]
    .iter()
    .any(|value| name.eq_ignore_ascii_case(value))
}

// HTML closes a paragraph before these block elements, even when </p> was
// omitted. In particular, an ordinary sequence of <p> elements is not nested.
fn closes_paragraph(name: &str) -> bool {
    is_heading(name)
        || [
            "address",
            "article",
            "aside",
            "blockquote",
            "details",
            "dialog",
            "dir",
            "div",
            "dd",
            "dl",
            "dt",
            "fieldset",
            "figcaption",
            "figure",
            "footer",
            "form",
            "header",
            "hgroup",
            "hr",
            "li",
            "main",
            "menu",
            "nav",
            "ol",
            "p",
            "pre",
            "search",
            "section",
            "table",
            "ul",
        ]
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// Inline font-weight only: a source file cannot depend on the reader's theme or
/// external stylesheets. Invalid declarations preserve the preceding/inherited value.
fn style_weight(style: &str) -> Option<u16> {
    let mut result = None;
    let mut result_important = false;
    for declaration in style.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("font-weight") {
            continue;
        }
        let value = value.trim();
        let (value, important) = if let Some((value, important)) = value.split_once('!') {
            if !important.trim().eq_ignore_ascii_case("important") {
                continue;
            }
            (value.trim(), true)
        } else {
            (value, false)
        };
        let weight = if value.eq_ignore_ascii_case("bold") {
            Some(700)
        } else if value.eq_ignore_ascii_case("normal") {
            Some(400)
        } else {
            value
                .parse::<u16>()
                .ok()
                .filter(|value| (100..=900).contains(value) && value % 100 == 0)
        };
        if weight.is_some() && (important || !result_important) {
            result = weight;
            result_important = important;
        }
    }
    result
}

fn attribute_weight(mut attributes: &str) -> Option<u16> {
    while !attributes.is_empty() {
        attributes = attributes.trim_start();
        let end = attributes
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(attributes.len());
        let name = &attributes[..end];
        attributes = attributes[end..].trim_start();
        let Some(rest) = attributes.strip_prefix('=') else {
            if end == 0 {
                return None;
            }
            continue;
        };
        attributes = rest.trim_start();
        let (value, rest) = if let Some(quote @ ('\'' | '"')) = attributes.chars().next() {
            let end = attributes[1..].find(quote)? + 1;
            (&attributes[1..end], &attributes[end + 1..])
        } else {
            let end = attributes
                .find(char::is_whitespace)
                .unwrap_or(attributes.len());
            (&attributes[..end], &attributes[end..])
        };
        if name.eq_ignore_ascii_case("style") {
            return style_weight(value);
        }
        attributes = rest;
    }
    None
}

fn raw_bold_ranges(raw: &str) -> Vec<Range<usize>> {
    SourceParser::default().line(raw)
}

/// Per-book state, advanced in source order before parallel line normalization.
/// Only the bounded element stack survives a preparation window; text and offsets
/// remain local to their original indexed line.
#[derive(Default)]
pub(crate) struct SourceParser {
    stack: Vec<Element>,
    comment: bool,
    pending: String,
    disabled: bool,
}

impl SourceParser {
    const MAX_DEPTH: usize = 256;
    const MAX_TAG_BYTES: usize = 64 << 10;

    fn disable(&mut self) {
        self.disabled = true;
        self.stack.clear();
        self.pending.clear();
    }

    pub(crate) fn line(&mut self, raw: &str) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let mut at = 0;
        while at < raw.len() && !self.disabled {
            if self.comment {
                let Some(end) = raw[at..].find("-->") else {
                    break;
                };
                self.comment = false;
                at += end + 3;
                continue;
            }
            if !self.pending.is_empty() {
                let end = raw[at..].find('>');
                let tail = &raw[at..end.map_or(raw.len(), |end| at + end)];
                if self.pending.len() + tail.len() > Self::MAX_TAG_BYTES {
                    self.disable();
                    break;
                }
                self.pending.push_str(tail);
                let Some(end) = end else {
                    self.pending.push(' ');
                    break;
                };
                let body = std::mem::take(&mut self.pending);
                self.tag(&body);
                at += end + 1;
                continue;
            }
            let next = raw[at..].find('<').map_or(raw.len(), |next| at + next);
            if at < next
                && self
                    .stack
                    .last()
                    .is_some_and(|element| element.weight >= 600 && !element.hidden)
            {
                ranges.push(at..next);
            }
            if next == raw.len() {
                break;
            }
            if raw[next..].starts_with("<!--") {
                self.comment = true;
                at = next + 4;
                continue;
            }
            let Some(end) = raw[next + 1..].find('>') else {
                let body = &raw[next + 1..];
                if body.len() > Self::MAX_TAG_BYTES {
                    self.disable();
                } else {
                    self.pending.push_str(body);
                    self.pending.push(' ');
                }
                break;
            };
            let end = next + 1 + end;
            self.tag(&raw[next + 1..end]);
            at = end + 1;
        }
        if self.disabled {
            Vec::new()
        } else {
            ranges
        }
    }

    fn tag(&mut self, body: &str) {
        let closing = body.starts_with('/');
        let body = body.strip_prefix('/').unwrap_or(body);
        let name_len = body.bytes().take_while(u8::is_ascii_alphanumeric).count();
        if name_len == 0 {
            return;
        }
        let name = &body[..name_len];
        if (is_void(name) || body.trim_end().ends_with('/')) && !name.eq_ignore_ascii_case("hr") {
            return;
        }
        if !is_void(name) && (body.len() > Self::MAX_TAG_BYTES || name_len > 128) {
            self.disable();
            return;
        }
        if closing {
            if let Some(index) = self
                .stack
                .iter()
                .rposition(|element| element.name.eq_ignore_ascii_case(name))
            {
                self.stack.truncate(index);
            }
            return;
        }
        if closes_paragraph(name) {
            // Do not cross HTML's button scope while looking for an open p.
            for index in (0..self.stack.len()).rev() {
                let open = &self.stack[index].name;
                if open.eq_ignore_ascii_case("p") {
                    self.stack.truncate(index);
                    break;
                }
                if ["button", "table", "td", "th", "html", "template"]
                    .iter()
                    .any(|boundary| open.eq_ignore_ascii_case(boundary))
                {
                    break;
                }
            }
        }
        // Adjacent list items and description-list entries likewise have
        // optional end tags. Stop at the containing list so a nested list
        // cannot close an item in its parent.
        let item = name.eq_ignore_ascii_case("li");
        let description = name.eq_ignore_ascii_case("dt") || name.eq_ignore_ascii_case("dd");
        if item || description {
            for index in (0..self.stack.len()).rev() {
                let open = &self.stack[index].name;
                if (item && open.eq_ignore_ascii_case("li"))
                    || (description
                        && (open.eq_ignore_ascii_case("dt") || open.eq_ignore_ascii_case("dd")))
                {
                    self.stack.truncate(index);
                    break;
                }
                if (item && (open.eq_ignore_ascii_case("ul") || open.eq_ignore_ascii_case("ol")))
                    || (description && open.eq_ignore_ascii_case("dl"))
                {
                    break;
                }
            }
        }
        // HTML table cells, rows and row groups can omit their end tags.
        // Stop at the nearest table so nested tables never close their parent.
        if ["tbody", "thead", "tfoot"]
            .iter()
            .any(|tag| name.eq_ignore_ascii_case(tag))
        {
            // A row may also have an implied tbody, absent from our stack.
            if let Some(table) = self
                .stack
                .iter()
                .rposition(|open| open.name.eq_ignore_ascii_case("table"))
            {
                let inside = &self.stack[table + 1..];
                let prior = inside
                    .iter()
                    .position(|open| {
                        ["tbody", "thead", "tfoot"]
                            .iter()
                            .any(|tag| open.name.eq_ignore_ascii_case(tag))
                    })
                    .or_else(|| {
                        inside
                            .iter()
                            .position(|open| open.name.eq_ignore_ascii_case("tr"))
                    });
                if let Some(prior) = prior {
                    self.stack.truncate(table + 1 + prior);
                }
            }
        }
        if name.eq_ignore_ascii_case("optgroup") {
            // An option can precede the first explicit optgroup.
            for index in (0..self.stack.len()).rev() {
                let open = &self.stack[index].name;
                if open.eq_ignore_ascii_case("option") {
                    self.stack.truncate(index);
                    break;
                }
                if open.eq_ignore_ascii_case("select") || open.eq_ignore_ascii_case("optgroup") {
                    break;
                }
            }
        }
        let (close, boundary): (&[&str], &[&str]) =
            if name.eq_ignore_ascii_case("td") || name.eq_ignore_ascii_case("th") {
                (&["td", "th"], &["tr", "table"])
            } else if name.eq_ignore_ascii_case("tr") {
                (&["tr"], &["table"])
            } else if is_heading(name) {
                (
                    &["h1", "h2", "h3", "h4", "h5", "h6"],
                    &["html", "table", "td", "th"],
                )
            } else if name.eq_ignore_ascii_case("option") {
                (&["option"], &["select", "datalist"])
            } else if name.eq_ignore_ascii_case("optgroup") {
                (&["optgroup"], &["select"])
            } else if name.eq_ignore_ascii_case("rt") || name.eq_ignore_ascii_case("rp") {
                (&["rt", "rp"], &["ruby"])
            } else {
                (&[], &[])
            };
        if !close.is_empty() {
            for index in (0..self.stack.len()).rev() {
                let open = &self.stack[index].name;
                if close.iter().any(|tag| open.eq_ignore_ascii_case(tag)) {
                    self.stack.truncate(index);
                    break;
                }
                if boundary.iter().any(|tag| open.eq_ignore_ascii_case(tag)) {
                    break;
                }
            }
        }
        if is_void(name) || body.trim_end().ends_with('/') {
            return;
        }
        if self.stack.len() == Self::MAX_DEPTH {
            self.disable();
            return;
        }
        let parent = self.stack.last();
        let default_weight = if is_heading(name)
            || name.eq_ignore_ascii_case("b")
            || name.eq_ignore_ascii_case("strong")
        {
            700
        } else {
            parent.map_or(400, |element| element.weight)
        };
        self.stack.push(Element {
            name: name.to_owned(),
            weight: attribute_weight(&body[name_len..]).unwrap_or(default_weight),
            hidden: parent.is_some_and(|element| element.hidden)
                || ["script", "style", "template"]
                    .iter()
                    .any(|value| name.eq_ignore_ascii_case(value)),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hebrew_query::{normalize_text_for_indexing, normalize_vocalized_text_for_indexing};
    use tantivy::tokenizer::SimpleTokenizer;

    fn fragments(raw: &str) -> Vec<String> {
        let text = normalize_text_for_indexing(raw);
        let spans = BoldSpans::from_html(raw, &text, None);
        spans
            .ranges(&text, false)
            .iter()
            .map(|range| text[range.clone()].to_owned())
            .collect()
    }

    #[test]
    fn headings_and_semantic_tags_count_without_reader_preferences() {
        assert_eq!(
            fragments("רגיל <b>פתיחה</b> רגיל <STRONG>דיבור</STRONG>"),
            ["פתיחה", "דיבור"]
        );
        for level in 1..=6 {
            assert_eq!(fragments(&format!("<h{level}>כותרת</h{level}>")), ["כותרת"]);
        }
        assert!(fragments("כותרת ללא סימון במקור").is_empty());
        assert!(fragments("<h7>לא כותרת נתמכת</h7>").is_empty());
    }

    #[test]
    fn inline_weight_cascade_and_normal_override() {
        assert_eq!(
            fragments("<b>א <span style='font-weight: normal'>ב</span> ג</b>"),
            ["א", "ג"]
        );
        assert_eq!(
            fragments("<span STYLE='color:red; FONT-WEIGHT:600 !important'>מודגש</span>"),
            ["מודגש"]
        );
        assert!(fragments("<span style='font-weight:500'>בינוני</span>").is_empty());
        assert!(fragments("<b style='font-weight:normal'>רגיל</b>").is_empty());
        assert_eq!(
            fragments("<span style='font-weight:bold; font-weight:invalid'>מודגש</span>"),
            ["מודגש"]
        );
        assert_eq!(fragments("<b><i>מודגש</i></b>"), ["מודגש"]);
        assert_eq!(
            fragments("<span style='font-weight:bold!important;font-weight:normal'>מודגש</span>"),
            ["מודגש"]
        );
        assert!(fragments(
            "<span style='font-weight:bold!important;font-weight:normal!important'>רגיל</span>"
        )
        .is_empty());
    }

    #[test]
    fn normalization_keeps_provenance_with_marks_and_presentation_forms() {
        let raw = " רגיל <b>שָׁלוֹם&nbsp;עוֹלָם</b> רגיל ";
        let plain = normalize_text_for_indexing(raw);
        let vocalized = normalize_vocalized_text_for_indexing(raw);
        let spans = BoldSpans::from_html(raw, &plain, Some(&vocalized));
        assert_eq!(
            spans
                .ranges(&plain, false)
                .iter()
                .map(|r| &plain[r.clone()])
                .collect::<Vec<_>>(),
            ["שלום עולם"]
        );
        assert_eq!(
            spans
                .ranges(&vocalized, true)
                .iter()
                .map(|r| &vocalized[r.clone()])
                .collect::<Vec<_>>(),
            ["שָׁלוֹם עוֹלָם"]
        );
        assert!(spans.ranges("טקסט שהשתנה", false).is_empty());
        assert_eq!(BoldSpans::decode(spans.encode().as_deref()), spans);
        let raw = "<b>אור</b>ָ";
        let plain = normalize_text_for_indexing(raw);
        let vocalized = normalize_vocalized_text_for_indexing(raw);
        let spans = BoldSpans::from_html(raw, &plain, Some(&vocalized));
        let plain_ranges = spans.ranges(&plain, false);
        let vocalized_ranges = spans.ranges(&vocalized, true);
        assert_eq!(plain_ranges.len(), 1);
        assert_eq!(plain_ranges[0], 0..plain.len());
        assert_eq!(vocalized_ranges.len(), 1);
        assert_eq!(vocalized_ranges[0], 0..vocalized.len());
    }

    #[test]
    fn token_positions_do_not_collapse_unbold_gaps() {
        let raw = "<b>first</b> ordinary <b>last</b>";
        let plain = normalize_text_for_indexing(raw);
        let spans = BoldSpans::from_html(raw, &plain, None);
        let mut analyzer = TextAnalyzer::from(SimpleTokenizer::default());
        let indexed = spans.tokenize(&plain, false, &mut analyzer).unwrap();
        assert_eq!(indexed.text, "first ordinary last");
        assert_eq!(
            indexed
                .tokens
                .iter()
                .map(|t| (&*t.text, t.position, t.offset_from, t.offset_to))
                .collect::<Vec<_>>(),
            [("first", 0, 0, 5), ("last", 2, 15, 19)]
        );
    }

    #[test]
    fn partial_word_emphasis_is_not_a_wholly_bold_token() {
        let raw = "<b>pre</b>fix";
        let plain = normalize_text_for_indexing(raw);
        let spans = BoldSpans::from_html(raw, &plain, None);
        let mut analyzer = TextAnalyzer::from(SimpleTokenizer::default());
        assert!(spans.tokenize(&plain, false, &mut analyzer).is_none());
    }

    #[test]
    fn source_lines_and_hidden_markup_do_not_leak_emphasis() {
        assert_eq!(fragments("<b>ראשון"), ["ראשון"]);
        assert!(fragments("שני</b>").is_empty());
        assert_eq!(fragments("<b>א<script>hidden</script>ב</b>"), ["א", "ב"]);
        assert!(fragments("<!-- <b>comment</b> -->").is_empty());
    }

    #[test]
    fn book_state_preserves_multiline_emphasis_without_crossing_normal_overrides() {
        let mut parser = SourceParser::default();
        let mut fragments = Vec::new();
        for raw in [
            "<b>א",
            "ב <span style='font-weight:normal'>ג",
            "ד</span> ה</b>",
            "ו",
        ] {
            let ranges = parser.line(raw);
            let text = normalize_text_for_indexing(raw);
            let spans = BoldSpans::from_ranges(raw, &ranges, &text, None);
            fragments.push(
                spans
                    .ranges(&text, false)
                    .iter()
                    .map(|range| text[range.clone()].to_owned())
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(fragments, [vec!["א"], vec!["ב"], vec!["ה"], vec![]]);
        let mut parser = SourceParser::default();
        assert!(parser.line("<!-- <b>א").is_empty());
        assert!(parser.line("<b>ב</b> --> ג").is_empty());
        assert!(parser.line("ד").is_empty());
    }

    #[test]
    fn optional_end_tags_close_styles_without_exhausting_the_book_stack() {
        let mut parser = SourceParser::default();
        assert!(!parser.line("<p><b>מודגש").is_empty());
        assert!(parser.line("<p>רגיל").is_empty());
        for _ in 0..300 {
            assert!(parser.line("<p>רגיל").is_empty());
        }
        assert!(!parser.line("<p><b>עדיין מודגש</b>").is_empty());

        let mut parser = SourceParser::default();
        assert!(!parser.line("<ul><li><b>ראשון").is_empty());
        assert!(parser.line("<li>שני").is_empty());
        for _ in 0..300 {
            assert!(parser.line("<li>רגיל").is_empty());
        }
        assert!(!parser.line("<li><b>מודגש</b>").is_empty());

        let mut parser = SourceParser::default();
        assert!(!parser.line("<ul><li><b>חיצוני<ul><li>פנימי").is_empty());
        assert!(!parser
            .line("</li></ul>עדיין חיצוני</b></li></ul>")
            .is_empty());
    }

    #[test]
    fn omitted_table_end_tags_close_styles_and_preserve_nested_tables() {
        let mut parser = SourceParser::default();
        assert!(!parser
            .line("<table><tr><td style='font-weight:bold'>מודגש")
            .is_empty());
        assert!(parser.line("<td>רגיל").is_empty());
        for _ in 0..300 {
            assert!(parser.line("<tr><td>רגיל<td>רגיל").is_empty());
        }
        assert!(!parser.line("<tr><td><b>עדיין מודגש</b>").is_empty());
        assert!(parser.line("<td>רגיל").is_empty());
        assert!(!parser
            .line("<tr><td style='font-weight:bold'>חיצוני<table><tr><td>פנימי")
            .is_empty());
        assert!(!parser.line("</td></tr></table>עדיין חיצוני").is_empty());
        assert!(parser.line("<td>רגיל</table>").is_empty());
    }

    #[test]
    fn omitted_row_group_and_other_optional_end_tags_are_bounded() {
        let mut parser = SourceParser::default();
        assert!(!parser
            .line("<table><thead style='font-weight:bold'><tr><td>כותרת")
            .is_empty());
        assert!(parser.line("<tbody><tr><td>רגיל").is_empty());
        for _ in 0..300 {
            assert!(parser.line("<tbody><tr><td>רגיל").is_empty());
        }
        assert!(!parser
            .line("<tbody><tr><td><strong>מודגש</strong></table>")
            .is_empty());
        assert!(parser.line("רגיל").is_empty());
        let mut parser = SourceParser::default();
        assert!(!parser
            .line("<table><tr><td style='font-weight:bold'>מודגש")
            .is_empty());
        assert!(parser.line("<tbody><tr><td>רגיל</table>").is_empty());
        let mut parser = SourceParser::default();
        assert!(!parser.line("<h1>ראשון<h2>שני</h2>").is_empty());
        assert!(parser.line("רגיל").is_empty());
        assert!(!parser
            .line("<select><option style='font-weight:bold'>ראשון")
            .is_empty());
        assert!(parser.line("<option>שני</select>").is_empty());
        let mut parser = SourceParser::default();
        assert!(!parser
            .line("<select><option style='font-weight:bold'>ראשון")
            .is_empty());
        assert!(parser
            .line("<optgroup label='x'><option>שני</select>")
            .is_empty());
        let mut parser = SourceParser::default();
        assert!(!parser
            .line("<dl><dt style='font-weight:bold'>מונח<dl><dt>פנימי</dl>חיצוני")
            .is_empty());
        assert!(parser.line("<dd>פירוש</dl>").is_empty());
    }

    #[test]
    fn stray_closers_do_not_add_emphasis_and_excessive_markup_fails_closed() {
        assert_eq!(fragments("<b>א</i>ב</b>"), ["אב"]);
        assert!(fragments(&format!("{}x{}", "<b>".repeat(257), "</b>".repeat(257))).is_empty());
        let raw = format!("<b>א<img src='data:{}'>ב</b>", "a".repeat(100_000));
        assert_eq!(fragments(&raw), [normalize_text_for_indexing(&raw)]);
        assert!(BoldSpans::decode(Some("not JSON"))
            .ranges("text", false)
            .is_empty());
    }
}
