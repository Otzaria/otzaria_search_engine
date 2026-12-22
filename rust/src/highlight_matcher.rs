//! Prepared, bounded display matching. Regexes only inspect individual index
//! tokens; phrase gaps are resolved with dynamic programming, never regex
//! backtracking. Work is O(words * tokens), plus linear token-regex matching.
//! Any-order phrases use the engine's own window search ([`WordWindows`]).

use std::collections::HashMap;
use std::sync::Arc;

use regex::{CaptureLocations, Regex, RegexBuilder};
use tantivy::tokenizer::{TokenStream, Tokenizer};

use crate::gap_phrase::{Proximity, WordWindows};
use crate::hebrew_query::{fold_presentation_form, is_word_mark, tag_breaks_word};
use crate::hebrew_tokenizer::{is_geresh, is_gershayim, is_transparent, HebrewTokenizer};

pub(crate) struct PreparedHighlightMatcher {
    // Indexed by the outer left word's `Edge` + 3 * the outer right word's.
    words: Vec<[Arc<Regex>; 9]>,
    independent_words: Vec<[Arc<Regex>; 3]>,
    proximity: Proximity,
    boundary_eligible: Vec<bool>,
    pdf_word_slots: Vec<usize>,
    groups: Vec<Self>,
    /// The groups are alternatives (a multi-word alternative's rewrites,
    /// Otzaria/otzaria#6351): a phrase match needs any one of them, not all.
    any_group: bool,
    cross_line: bool,
}

/// How an outer word may sit in its token.
struct Edge;

impl Edge {
    const WHOLE: usize = 0;
    const AFFIXES: usize = 1;
    const ANY: usize = 2;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub start: usize,
    pub end: usize,
    /// Relative to `start`, in Dart/JavaScript UTF-16 code units.
    pub word_ranges: Vec<Range>,
}

impl PreparedHighlightMatcher {
    pub(crate) fn new(
        branches: Vec<Vec<(String, String, String)>>,
        proximity: Proximity,
        boundary_eligible: Vec<bool>,
    ) -> Result<Self, regex::Error> {
        let mut cache = HashMap::<String, Arc<Regex>>::new();
        let word_count = branches.len();
        // Any order has no outer words: each keeps its own affixes, exactly as
        // the engine's per-word pattern does, whatever the boundary request.
        let edges = !proximity.is_any_order();
        let mut words = Vec::with_capacity(word_count);
        let mut independent_words = Vec::with_capacity(word_count);
        let mut compile = |pattern: String| -> Result<Arc<Regex>, regex::Error> {
            if let Some(regex) = cache.get(&pattern) {
                return Ok(regex.clone());
            }
            let regex = Arc::new(RegexBuilder::new(&pattern).case_insensitive(true).build()?);
            cache.insert(pattern, regex.clone());
            Ok(regex)
        };
        for (i, branches) in branches.into_iter().enumerate() {
            let roots: Vec<String> = branches
                .iter()
                .map(|(_, root, _)| format!("({root})"))
                .collect();
            let roots = roots.join("|");
            let affixed: Vec<String> = branches
                .iter()
                .map(|(lead, root, trail)| format!("(?:{lead})({root})(?:{trail})"))
                .collect();
            // An expanded word's waiver admits its own affixes, never any
            // letters: "שבת" with prefixes alone does not paint "מחשבתו".
            independent_words.push([
                compile(format!("\\A(?:{roots})\\z"))?,
                compile(format!("\\A(?:{})\\z", affixed.join("|")))?,
                compile(format!("(?:{roots})"))?,
            ]);
            let mut modes = Vec::with_capacity(9);
            for mode in 0..9 {
                let alternatives: Vec<String> = branches
                    .iter()
                    .map(|(lead, root, trail)| {
                        let lead = match (edges && i == 0).then_some(mode % 3) {
                            Some(Edge::WHOLE) => "",
                            Some(Edge::ANY) => ".*?",
                            _ => lead.as_str(),
                        };
                        let trail = match (edges && i + 1 == word_count).then_some(mode / 3) {
                            Some(Edge::WHOLE) => "",
                            Some(Edge::ANY) => ".*",
                            _ => trail.as_str(),
                        };
                        format!("(?:{lead})({root})(?:{trail})")
                    })
                    .collect();
                modes.push(compile(format!("\\A(?:{})\\z", alternatives.join("|")))?);
            }
            words.push(modes.try_into().unwrap());
        }
        Ok(Self {
            words,
            independent_words,
            proximity,
            boundary_eligible,
            pdf_word_slots: (0..word_count).collect(),
            groups: Vec::new(),
            any_group: false,
            cross_line: true,
        })
    }

    /// Each group remains a complete phrase, even when the caller asks for word matches.
    pub(crate) fn from_groups(groups: Vec<Self>, cross_line: bool) -> Self {
        Self {
            words: Vec::new(),
            independent_words: Vec::new(),
            proximity: Proximity::Ordered(Vec::new()),
            boundary_eligible: groups
                .iter()
                .flat_map(|group| group.boundary_eligible.iter().copied())
                .collect(),
            pdf_word_slots: Vec::new(),
            groups,
            any_group: false,
            cross_line,
        }
    }

    /// Like [`Self::from_groups`], but each group is an alternative phrase:
    /// the matches of every group that matches are painted.
    pub(crate) fn from_alternatives(groups: Vec<Self>) -> Self {
        Self {
            any_group: true,
            ..Self::from_groups(groups, true)
        }
    }

    pub(crate) fn allows_cross_line(&self) -> bool {
        self.cross_line
    }

    pub(crate) fn with_pdf_word_keys(mut self, words: Vec<String>) -> Self {
        let mut slots = HashMap::new();
        self.pdf_word_slots = words
            .into_iter()
            .map(|word| {
                let next = slots.len();
                *slots.entry(word).or_insert(next)
            })
            .collect();
        self
    }

    fn find_group_matches(
        &self,
        data: &str,
        require_boundaries: &[bool],
        require_all: bool,
        allowed: Option<&[std::ops::Range<usize>]>,
    ) -> Vec<Match> {
        let mut offset = 0;
        let mut matches = Vec::new();
        for group in &self.groups {
            let end = offset + group.boundary_eligible.len();
            let found = group.find_matches_in_ranges(
                data,
                require_boundaries.get(offset..end).unwrap_or(&[]),
                allowed,
            );
            if require_all && found.is_empty() {
                return Vec::new();
            }
            matches.extend(found);
            offset = end;
        }
        matches.sort_unstable_by_key(|matched| (matched.start, matched.end));
        let mut merged: Vec<Match> = Vec::new();
        for matched in matches {
            if let Some(last) = merged.last_mut().filter(|last| matched.start <= last.end) {
                let shift = matched.start - last.start;
                last.end = last.end.max(matched.end);
                last.word_ranges
                    .extend(matched.word_ranges.into_iter().map(|range| Range {
                        start: shift + range.start,
                        end: shift + range.end,
                    }));
                last.word_ranges
                    .sort_unstable_by_key(|range| (range.start, range.end));
                let mut ranges: Vec<Range> = Vec::new();
                for range in last.word_ranges.drain(..) {
                    if let Some(previous) = ranges.last_mut().filter(|old| range.start <= old.end) {
                        previous.end = previous.end.max(range.end);
                    } else {
                        ranges.push(range);
                    }
                }
                last.word_ranges = ranges;
            } else {
                merged.push(matched);
            }
        }
        merged
    }

    pub(crate) fn find_matches(&self, data: &str, require_boundaries: &[bool]) -> Vec<Match> {
        self.find_matches_in_ranges(data, require_boundaries, None)
    }

    pub(crate) fn find_matches_in_bold(
        &self,
        data: &str,
        require_boundaries: &[bool],
    ) -> Vec<Match> {
        let ranges = crate::bold_text::source_utf16_ranges(data);
        self.find_matches_in_ranges(data, require_boundaries, Some(&ranges))
    }

    pub(crate) fn find_matches_in_ranges(
        &self,
        data: &str,
        require_boundaries: &[bool],
        allowed: Option<&[std::ops::Range<usize>]>,
    ) -> Vec<Match> {
        if !self.groups.is_empty() {
            return self.find_group_matches(data, require_boundaries, !self.any_group, allowed);
        }
        if self.words.is_empty() || data.is_empty() {
            return Vec::new();
        }
        if self.words.len() == 1 {
            return self.find_word_matches_in_ranges(data, require_boundaries, allowed);
        }
        let text = MappedText::strip_markup(data);
        let mut tokenizer = HebrewTokenizer {
            emit_quote_free: true,
            keep_marks: false,
        };
        let mut stream = tokenizer.token_stream(&text.text);
        let mut candidates: Vec<Vec<Option<Range>>> = vec![Vec::new(); self.words.len()];
        let mut mapped = MappedText::default();
        let mut plans: Vec<(&Regex, CaptureLocations)> = (0..self.words.len())
            .map(|i| {
                let edge = self.edge(i, require_boundaries);
                let left = if i == 0 { edge } else { Edge::WHOLE };
                let right = if i + 1 == self.words.len() {
                    edge
                } else {
                    Edge::WHOLE
                };
                let regex = &*self.words[i][left + 3 * right];
                (regex, regex.capture_locations())
            })
            .collect();
        while stream.advance() {
            let token = stream.token();
            let position = token.position;
            if candidates[0].len() <= position {
                for row in &mut candidates {
                    row.resize(position + 1, None);
                }
            }
            if allowed.is_some_and(|ranges| {
                !crate::bold_text::contains(
                    ranges,
                    text.starts[token.offset_from],
                    text.ends[token.offset_to - 1],
                )
            }) {
                continue;
            }
            text.normalized_token(
                token.offset_from,
                token.offset_to,
                !token.text.contains(['\'', '"']),
                &mut mapped,
            );
            for (i, (regex, locs)) in plans.iter_mut().enumerate() {
                if candidates[i][position].is_some() {
                    continue;
                }
                if regex.captures_read(locs, &mapped.text).is_some() {
                    if let Some((start, end)) = first_group(locs) {
                        if start < end {
                            candidates[i][position] = Some(Range {
                                start: mapped.starts[start],
                                end: mapped.ends[end - 1],
                            });
                        }
                    }
                }
            }
        }
        self.resolve(candidates)
    }

    pub(crate) fn find_word_matches(&self, data: &str, require_boundaries: &[bool]) -> Vec<Match> {
        self.find_word_matches_in_ranges(data, require_boundaries, None)
    }

    pub(crate) fn find_word_matches_in_bold(
        &self,
        data: &str,
        require_boundaries: &[bool],
    ) -> Vec<Match> {
        let ranges = crate::bold_text::source_utf16_ranges(data);
        self.find_word_matches_in_ranges(data, require_boundaries, Some(&ranges))
    }

    pub(crate) fn find_word_matches_in_ranges(
        &self,
        data: &str,
        require_boundaries: &[bool],
        allowed: Option<&[std::ops::Range<usize>]>,
    ) -> Vec<Match> {
        if !self.groups.is_empty() {
            return self.find_group_matches(data, require_boundaries, false, allowed);
        }
        let text = MappedText::strip_markup(data);
        let mut ranges = Vec::new();
        self.visit_word_ranges_in_scope(&text, require_boundaries, allowed, |_, range| {
            ranges.push(range)
        });
        Self::word_matches(ranges)
    }

    pub(crate) fn find_pdf_word_matches(
        &self,
        data: &str,
        require_boundaries: &[bool],
        min_words: &dyn Fn(usize) -> usize,
    ) -> Vec<Match> {
        // חלופות-ביטוי: לכל שכתוב מילים משלו, וצובעים כל קבוצה שנמצאה.
        if self.any_group {
            let mut offset = 0;
            let mut ranges = Vec::new();
            for group in &self.groups {
                let end = offset + group.boundary_eligible.len();
                let boundaries = require_boundaries.get(offset..end).unwrap_or(&[]);
                ranges.extend(
                    group
                        .find_pdf_word_matches(data, boundaries, min_words)
                        .into_iter()
                        .map(|m| Range {
                            start: m.start,
                            end: m.end,
                        }),
                );
                offset = end;
            }
            return Self::word_matches(ranges);
        }
        let mut text = MappedText::default();
        let mut line_ends = Vec::new();
        let mut end = 0;
        for c in data.chars() {
            let start = end;
            end += c.len_utf16();
            if c == '\n' {
                line_ends.push(end);
            }
            text.push(c, start, end);
        }
        line_ends.push(end);

        let Some(word_count) = self.pdf_word_slots.iter().max().map(|slot| slot + 1) else {
            return Vec::new();
        };
        let required = min_words(word_count);
        let mut page_words = vec![false; word_count];
        let mut line_words = vec![false; word_count];
        let mut page = Vec::new();
        let mut matching_lines = Vec::new();
        let mut line = 0;
        let mut first = 0;
        self.visit_word_ranges(&text, require_boundaries, |word, range| {
            if range.start >= line_ends[line] {
                if line_words.iter().filter(|&&seen| seen).count() >= required {
                    matching_lines.extend_from_slice(&page[first..]);
                }
                first = page.len();
                line += line_ends[line..].partition_point(|&end| end <= range.start);
                line_words.fill(false);
            }
            let slot = self.pdf_word_slots[word];
            line_words[slot] = true;
            page_words[slot] = true;
            page.push(range);
        });
        if line_words.iter().filter(|&&seen| seen).count() >= required {
            matching_lines.extend_from_slice(&page[first..]);
        }
        if !matching_lines.is_empty() {
            Self::word_matches(matching_lines)
        } else if page_words.iter().filter(|&&seen| seen).count() >= required {
            Self::word_matches(page)
        } else {
            Vec::new()
        }
    }

    fn visit_word_ranges(
        &self,
        text: &MappedText,
        require_boundaries: &[bool],
        visit: impl FnMut(usize, Range),
    ) {
        self.visit_word_ranges_in_scope(text, require_boundaries, None, visit);
    }

    fn visit_word_ranges_in_scope(
        &self,
        text: &MappedText,
        require_boundaries: &[bool],
        allowed: Option<&[std::ops::Range<usize>]>,
        mut visit: impl FnMut(usize, Range),
    ) {
        let mut tokenizer = HebrewTokenizer {
            emit_quote_free: true,
            keep_marks: false,
        };
        let mut stream = tokenizer.token_stream(&text.text);
        let mut mapped = MappedText::default();
        let mut plans: Vec<(&Regex, usize, CaptureLocations)> = self
            .independent_words
            .iter()
            .enumerate()
            .map(|(i, patterns)| {
                let edge = self.edge(i, require_boundaries);
                (&*patterns[edge], edge, patterns[edge].capture_locations())
            })
            .collect();
        while stream.advance() {
            let token = stream.token();
            if allowed.is_some_and(|ranges| {
                !crate::bold_text::contains(
                    ranges,
                    text.starts[token.offset_from],
                    text.ends[token.offset_to - 1],
                )
            }) {
                continue;
            }
            text.normalized_token(
                token.offset_from,
                token.offset_to,
                !token.text.contains(['\'', '"']),
                &mut mapped,
            );
            for (word, (regex, edge, locs)) in plans.iter_mut().enumerate() {
                let haystack = mapped.text.as_str();
                let mut at = 0;
                let mut last_end = None;
                // Only a waived plain word may occur more than once in a token.
                while let Some(mut found) = regex.captures_read_at(locs, haystack, at) {
                    // As in `captures_iter`: skip an empty match touching the previous one.
                    if found.is_empty() && Some(found.end()) == last_end {
                        if at + 1 > haystack.len() {
                            break;
                        }
                        let Some(next) = regex.captures_read_at(locs, haystack, at + 1) else {
                            break;
                        };
                        found = next;
                    }
                    let Some((start, end)) = first_group(locs) else {
                        break;
                    };
                    if start == end {
                        break;
                    }
                    visit(
                        word,
                        Range {
                            start: mapped.starts[start],
                            end: mapped.ends[end - 1],
                        },
                    );
                    if *edge != Edge::ANY {
                        break;
                    }
                    at = found.end();
                    last_end = Some(found.end());
                }
            }
        }
    }

    fn word_matches(mut ranges: Vec<Range>) -> Vec<Match> {
        ranges.sort_by_key(|r| (r.start, r.end));
        let mut matches = Vec::new();
        let mut previous_end = 0;
        for range in ranges {
            if range.start < previous_end {
                continue;
            }
            previous_end = range.end;
            matches.push(Match {
                start: range.start,
                end: range.end,
                word_ranges: vec![Range {
                    start: 0,
                    end: range.end - range.start,
                }],
            });
        }
        matches
    }

    /// A caller waiving a plain word's boundary asks for the root anywhere in
    /// the token: partial-word display, or a quote cut mid-word.
    fn edge(&self, word: usize, require_boundaries: &[bool]) -> usize {
        let eligible = self.boundary_eligible[word];
        match require_boundaries.get(word).copied().unwrap_or(eligible) {
            true => Edge::WHOLE,
            false if eligible => Edge::ANY,
            false => Edge::AFFIXES,
        }
    }

    fn resolve(&self, candidates: Vec<Vec<Option<Range>>>) -> Vec<Match> {
        let token_count = candidates[0].len();
        if token_count == 0 {
            return Vec::new();
        }
        let gaps = match &self.proximity {
            Proximity::Ordered(gaps) => gaps,
            &Proximity::AnyOrder { max_span } => {
                return Self::resolve_any_order(&candidates, max_span)
            }
        };
        let word_count = candidates.len();
        // A successor is the earliest next position that can complete the
        // entire remaining phrase. A greedy choice without this viability
        // pass loses valid paths when a later word has a tighter gap.
        let mut successor = vec![vec![None; token_count]; word_count.saturating_sub(1)];
        let mut viable: Vec<bool> = candidates[word_count - 1]
            .iter()
            .map(Option::is_some)
            .collect();
        for i in (0..word_count.saturating_sub(1)).rev() {
            let mut next = vec![None; token_count + 1];
            for p in (0..token_count).rev() {
                next[p] = if viable[p] { Some(p) } else { next[p + 1] };
            }
            for (p, candidate) in candidates[i].iter().enumerate() {
                let max_next = p.saturating_add(gaps[i] as usize).saturating_add(1);
                successor[i][p] = if candidate.is_some() {
                    next[p + 1].filter(|&q| q <= max_next)
                } else {
                    None
                };
                viable[p] = successor[i][p].is_some();
            }
        }
        let mut matches = Vec::new();
        let mut previous_end = 0;
        for (p, &can_complete) in viable.iter().enumerate() {
            if !can_complete {
                continue;
            }
            let first = candidates[0][p].unwrap();
            if first.start < previous_end {
                continue;
            }
            let mut ranges = vec![first];
            let mut position = p;
            for i in 0..word_count.saturating_sub(1) {
                position = successor[i][position].unwrap();
                ranges.push(candidates[i + 1][position].unwrap());
            }
            let end = ranges.last().unwrap().end;
            previous_end = end;
            matches.push(Match {
                start: first.start,
                end,
                word_ranges: ranges
                    .into_iter()
                    .map(|r| Range {
                        start: r.start - first.start,
                        end: r.end - first.start,
                    })
                    .collect(),
            });
        }
        matches
    }

    /// Non-overlapping windows, each ending as early as possible, in which every
    /// word takes its own token position — the engine's any-order verifier.
    fn resolve_any_order(candidates: &[Vec<Option<Range>>], max_span: u32) -> Vec<Match> {
        let mut windows = WordWindows::default();
        windows.reset(candidates.len());
        let mut slots = Vec::new();
        for position in 0..candidates[0].len() {
            let Ok(at) = u32::try_from(position) else {
                break;
            };
            for (word, row) in candidates.iter().enumerate() {
                if let Some(range) = row[position] {
                    if windows.push(at, word).is_some() {
                        slots.push(range);
                    }
                }
            }
        }
        let mut matches = Vec::new();
        let mut assignment = Vec::new();
        let mut from = 0;
        while let Some(last) = windows.next_window(from, max_span, &mut assignment) {
            let mut ranges: Vec<Range> = assignment
                .iter()
                .enumerate()
                .map(|(word, &entry)| slots[windows.slot(entry, word)])
                .collect();
            ranges.sort_by_key(|r| (r.start, r.end));
            let start = ranges[0].start;
            let end = ranges.iter().map(|r| r.end).max().unwrap();
            matches.push(Match {
                start,
                end,
                word_ranges: ranges
                    .into_iter()
                    .map(|r| Range {
                        start: r.start - start,
                        end: r.end - start,
                    })
                    .collect(),
            });
            from = last + 1;
        }
        matches
    }
}

/// Each emitted UTF-8 byte maps to the original UTF-16 character range.
/// Token normalization may delete punctuation or expand a presentation form;
/// this mapping preserves exact display offsets through both operations.
#[derive(Default)]
struct MappedText {
    text: String,
    starts: Vec<usize>,
    ends: Vec<usize>,
}

impl MappedText {
    const MAX_INITIAL_CAPACITY: usize = 1024;

    fn push(&mut self, c: char, start: usize, end: usize) {
        self.text.push(c);
        self.starts.extend(std::iter::repeat_n(start, c.len_utf8()));
        self.ends.extend(std::iter::repeat_n(end, c.len_utf8()));
    }

    fn extend_last(&mut self, end: usize) {
        if let Some(c) = self.text.chars().next_back() {
            let n = self.ends.len();
            self.ends[n - c.len_utf8()..].fill(end);
        }
    }

    fn strip_markup(data: &str) -> Self {
        // Tags and entities can disappear entirely, so bound the reservation
        // based on raw input size. Longer visible text grows normally.
        let capacity = data.len().min(Self::MAX_INITIAL_CAPACITY);
        let mut out = Self {
            text: String::with_capacity(capacity),
            starts: Vec::with_capacity(capacity),
            ends: Vec::with_capacity(capacity),
        };
        let mut byte = 0;
        let mut utf16 = 0;
        let mut has_tag_end = true;
        let mut has_entity_end = true;
        while byte < data.len() {
            let rest = &data[byte..];
            let c = rest.chars().next().unwrap();
            if c == '<' && has_tag_end {
                if let Some(close) = rest.find('>') {
                    let end = utf16 + rest[..=close].encode_utf16().count();
                    if tag_breaks_word(data, byte, byte + close) {
                        out.push(' ', utf16, end);
                    }
                    byte += close + 1;
                    utf16 = end;
                    continue;
                }
                // Once no closing delimiter remains, never rescan the suffix
                // for each later '<'. Malformed markup stays linear too.
                has_tag_end = false;
            } else if c == '&' && has_entity_end {
                if let Some(close) = rest.find(';') {
                    if close <= 1 {
                        out.push(c, utf16, utf16 + c.len_utf16());
                        byte += c.len_utf8();
                        utf16 += c.len_utf16();
                        continue;
                    }
                    let end = utf16 + rest[..=close].encode_utf16().count();
                    if matches!(&rest[..=close], "&nbsp;" | "&thinsp;" | "&ensp;" | "&emsp;") {
                        out.push(' ', utf16, end);
                    }
                    byte += close + 1;
                    utf16 = end;
                    continue;
                }
                has_entity_end = false;
            }
            let end = utf16 + c.len_utf16();
            out.push(c, utf16, end);
            byte += c.len_utf8();
            utf16 = end;
        }
        out
    }

    /// Writes the token into `out`, reused across tokens to spare its allocations.
    fn normalized_token(&self, start: usize, end: usize, quote_free: bool, out: &mut Self) {
        out.text.clear();
        out.starts.clear();
        out.ends.clear();
        for (i, c) in self.text[start..end].char_indices() {
            let source_start = self.starts[start + i];
            let source_end = self.ends[start + i];
            if is_word_mark(c) {
                out.extend_last(source_end);
            } else if is_transparent(c) {
                continue;
            } else if is_geresh(c) || is_gershayim(c) {
                if quote_free {
                    continue;
                }
                let mut quote = if is_geresh(c) { '\'' } else { '"' };
                if quote == '\'' && out.text.ends_with('\'') {
                    let previous_start = out.starts.pop().unwrap();
                    out.ends.pop();
                    out.text.pop();
                    quote = '"';
                    out.push(quote, previous_start, source_end);
                } else if quote == '"' && out.text.ends_with('"') {
                    out.extend_last(source_end);
                } else {
                    out.push(quote, source_start, source_end);
                }
            } else if let Some(folded) = fold_presentation_form(c) {
                for f in folded.chars().filter(|c| !is_word_mark(*c)) {
                    out.push(f, source_start, source_end);
                }
            } else {
                out.push(c, source_start, source_end);
            }
        }
    }
}

/// The first participating capture group after the whole match.
fn first_group(locs: &CaptureLocations) -> Option<(usize, usize)> {
    (1..locs.len()).find_map(|group| locs.get(group))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_highlight::{build_display_highlight, build_display_highlight_from_terms};

    fn options(query: &str, enabled: &[&str]) -> HashMap<String, HashMap<String, bool>> {
        crate::hebrew_query::split_query_words(query)
            .iter()
            .enumerate()
            .map(|(i, word)| {
                (
                    format!("{word}_{i}"),
                    enabled.iter().map(|s| (s.to_string(), true)).collect(),
                )
            })
            .collect()
    }

    fn matcher(query: &str, enabled: &[&str], distance: u32) -> PreparedHighlightMatcher {
        build_display_highlight(
            query,
            distance,
            &HashMap::new(),
            &HashMap::new(),
            &options(query, enabled),
            false,
        )
        .unwrap()
        .matcher
    }

    #[test]
    fn discarded_markup_does_not_reserve_the_raw_lines_mapping_size() {
        let suffix = "😀 <b>שַׁבָּת</b>";
        let lines = [
            format!("<span data-note=\"{}\"></span>{suffix}", "x".repeat(65_536)),
            format!("&{};{suffix}", "x".repeat(65_536)),
            format!("{}{suffix}", "<i></i>".repeat(8192)),
        ];
        let plan = matcher("שבת", &[], 0);
        for data in lines {
            let mapped = MappedText::strip_markup(&data);
            assert_eq!(mapped.text, "😀 שַׁבָּת");
            assert!(mapped.text.capacity() <= MappedText::MAX_INITIAL_CAPACITY);
            assert!(mapped.starts.capacity() <= MappedText::MAX_INITIAL_CAPACITY);
            assert!(mapped.ends.capacity() <= MappedText::MAX_INITIAL_CAPACITY);
            assert_eq!(mapped.starts.len(), mapped.text.len());
            assert_eq!(mapped.ends.len(), mapped.text.len());

            let found = plan.find_matches(&data, &[]);
            assert_eq!(found.len(), 1);
            let start = data[..data.find('ש').unwrap()].encode_utf16().count();
            assert_eq!(found[0].start, start);
            assert_eq!(found[0].end, start + "שַׁבָּת".encode_utf16().count());
        }
    }

    #[test]
    fn long_visible_lines_grow_and_keep_their_utf16_source_ranges() {
        let part = "😀 אָמַר&nbsp;";
        let data = part.repeat(200);
        let mapped = MappedText::strip_markup(&data);
        assert_eq!(mapped.text, "😀 אָמַר ".repeat(200));
        assert!(mapped.text.len() > MappedText::MAX_INITIAL_CAPACITY);
        assert_eq!(mapped.starts.len(), mapped.text.len());
        assert_eq!(mapped.ends.len(), mapped.text.len());

        let found = matcher("אמר", &[], 0).find_matches(&data, &[]);
        assert_eq!(found.len(), 200);
        for (i, found) in found.iter().enumerate() {
            let start = i * part.encode_utf16().count() + "😀 ".encode_utf16().count();
            assert_eq!(found.start, start);
            assert_eq!(found.end, start + "אָמַר".encode_utf16().count());
        }
    }

    #[test]
    fn morphology_uses_each_spelling_variants_bound() {
        let plan = matcher("אמר תורה", &["חלק ממילה", "כתיב מלא/חסר"], 0);
        let found = plan.find_matches("אמר אאבתרה", &[]);
        assert_eq!(
            found,
            vec![Match {
                start: 0,
                end: 10,
                word_ranges: vec![Range { start: 0, end: 3 }, Range { start: 7, end: 10 }]
            }]
        );
        assert!(plan.find_matches("אמר אאאבתורה", &[]).is_empty());
        let from_terms = build_display_highlight_from_terms(
            "אמר תורה",
            0,
            &HashMap::new(),
            &HashMap::new(),
            &options("אמר תורה", &["חלק ממילה", "כתיב מלא/חסר"]),
            &[vec!["אמר".into()], vec!["אאבתרה".into()]],
            false,
        )
        .unwrap();
        assert_eq!(from_terms.matcher.find_matches("אמר אאבתרה", &[]), found);
    }

    #[test]
    fn shorter_alternatives_keep_their_own_prefix_bound() {
        let plan = build_display_highlight(
            "אמר תורה",
            0,
            &HashMap::new(),
            &HashMap::from([(1, vec!["ב".into()])]),
            &options("אמר תורה", &["קידומות"]),
            false,
        )
        .unwrap()
        .matcher;
        assert_eq!(plan.find_matches("אמר אאגגדב", &[]).len(), 1);
        assert!(plan.find_matches("אמר אאגגדדתורה", &[]).is_empty());
    }

    #[test]
    fn grammatical_prefixes_do_not_accept_arbitrary_letters() {
        let plan = matcher("אמר תורה", &["קידומות דקדוקיות"], 0);
        assert_eq!(plan.find_matches("אמר כשבהתורה", &[]).len(), 1);
        assert!(plan.find_matches("אמר אבגדתורה", &[]).is_empty());
    }

    #[test]
    fn gap_viability_can_choose_a_later_intermediate_match() {
        let plan = build_display_highlight(
            "א ב ג",
            0,
            &HashMap::from([("0-1".into(), "2".into()), ("1-2".into(), "0".into())]),
            &HashMap::new(),
            &HashMap::new(),
            false,
        )
        .unwrap()
        .matcher;
        let found = plan.find_matches("א ב ד ב ג", &[]);
        assert_eq!(
            found[0].word_ranges,
            vec![
                Range { start: 0, end: 1 },
                Range { start: 6, end: 7 },
                Range { start: 8, end: 9 }
            ]
        );
    }

    #[test]
    fn near_misses_are_bounded_even_when_final_word_is_present_elsewhere() {
        let plan = matcher("אמר אמר אמר אמר גיטין", &["קידומות"], 30);
        let repeated = "ואמר ".repeat(1000);
        assert!(plan.find_matches(&repeated, &[]).is_empty());
        assert!(plan
            .find_matches(&format!("גיטין {repeated}"), &[])
            .is_empty());
        assert!(plan
            .find_matches(&format!("{repeated}{}גיטין", "דבר ".repeat(31)), &[])
            .is_empty());
        let found = plan.find_matches(&format!("{repeated}גיטין"), &[]);
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn single_word_partial_paints_tokens_within_its_windows() {
        let plan = matcher("א", &["חלק ממילה"], 0);
        // One root per token the search could match, without overlap.
        let found = plan.find_matches("אאא בא אב", &[]);
        assert_eq!(found.len(), 3);
        assert!(plan.find_matches("אאא", &[true]).is_empty());
        // A token longer than root + windows is no match; scanning stays linear.
        assert!(plan.find_word_matches(&"א".repeat(10_000), &[]).is_empty());
    }

    #[test]
    fn caller_waived_boundary_paints_inside_the_token() {
        // The app waives boundaries for partial-word highlighting and counting.
        let plain = matcher("אמר", &[], 0);
        assert!(plain.find_matches("ויאמר משה", &[]).is_empty());
        assert_eq!(plain.find_matches("וַיֹּאמֶר משה אמר", &[false]).len(), 2);
        assert_eq!(plain.find_matches("אמר ויאמר ונאמר", &[false]).len(), 3);
        // ...and for a quote whose selection stopped mid-word.
        let quote = matcher("שֶׁנָּדַרְתָּ עָשִׂיתָ – יְה", &[], 0);
        let text = "אִם כְּמָה שֶׁנָּדַרְתָּ עָשִׂיתָ – יְהֵא נֶדֶר";
        assert!(quote.find_matches(text, &[]).is_empty());
        assert_eq!(quote.find_matches(text, &[false, false, false]).len(), 1);
        // A word with its own affix options keeps their window when waived.
        let prefixes = matcher("שבת", &["קידומות"], 0);
        assert!(prefixes.find_matches("מחשבתו", &[false]).is_empty());
        let phrase = matcher("שבת קודש", &["קידומות"], 0);
        assert!(phrase.find_matches("שבת קודשו", &[false, false]).is_empty());
    }

    #[test]
    fn single_word_affixes_bound_the_painted_token() {
        // Prefixes alone: the root may not sit inside a longer word.
        let prefixes = matcher("שבת", &["קידומות"], 0);
        assert_eq!(prefixes.find_matches("בשבת", &[]).len(), 1);
        assert!(prefixes.find_matches("מחשבתו", &[]).is_empty());
        assert!(prefixes.find_matches("שבתות", &[]).is_empty());
        let gram = matcher("שבת", &["קידומות דקדוקיות"], 0);
        assert_eq!(gram.find_matches("ובשבת", &[]).len(), 1);
        assert!(gram.find_matches("מחשבת", &[]).is_empty());
        // Part of a word paints the root inside the word, as the search finds it.
        let partial = matcher("שבת", &["חלק ממילה"], 0);
        assert_eq!(partial.find_matches("מחשבתו", &[]).len(), 1);
        // A footnote number glued before the word, as the search finds it.
        assert_eq!(prefixes.find_matches("עיין 28שבת שם", &[]).len(), 1);
        assert_eq!(partial.find_matches("עיין 448שבתות", &[]).len(), 1);
        // The outer words of a phrase obey the same bounds.
        let phrase = matcher("שבת קודש", &["קידומות"], 0);
        assert_eq!(phrase.find_matches("בשבת קודש", &[]).len(), 1);
        assert!(phrase.find_matches("שבתו קודש", &[]).is_empty());
        assert!(phrase.find_matches("שבת קודשו", &[]).is_empty());
    }

    #[test]
    fn source_ranges_use_utf16_and_include_marks_across_inline_markup() {
        let plan = matcher("אמר משה", &["קידומות"], 0);
        let data = "😀 אָמַר <b>וּ</b>מֹשֶׁה";
        let found = plan.find_matches(data, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].start, 3);
        let units: Vec<u16> = data.encode_utf16().collect();
        let roots: Vec<String> = found[0]
            .word_ranges
            .iter()
            .map(|r| {
                String::from_utf16(&units[found[0].start + r.start..found[0].start + r.end])
                    .unwrap()
            })
            .collect();
        assert_eq!(roots, ["אָמַר", "מֹשֶׁה"]);
        assert_eq!(
            matcher("מילה", &[], 0).find_matches("מי<b>לה", &[]).len(),
            1
        );
        assert!(matcher("מילה", &[], 0)
            .find_matches("מי<br>לה", &[])
            .is_empty());
    }

    #[test]
    fn bold_candidates_preserve_gaps_and_select_the_later_real_occurrence() {
        let plan = matcher("אור עולם", &[], 0);
        let data = "😀 אור רגיל <b>אור</b> <b>עולם</b>";
        let found = plan.find_matches_in_bold(data, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].start, "😀 אור רגיל <b>".encode_utf16().count());
        assert_eq!(found[0].word_ranges.len(), 2);
        assert!(plan
            .find_matches_in_bold("<b>אור</b> טקסט <b>עולם</b>", &[])
            .is_empty());
        assert_eq!(
            matcher("אור עולם", &[], 1)
                .find_matches_in_bold("<b>אור</b> טקסט <b>עולם</b>", &[])
                .len(),
            1
        );
        assert!(matcher("אור", &[], 0)
            .find_matches_in_bold("<b>או</b>ר", &[])
            .is_empty());
        assert_eq!(
            matcher("אור", &[], 0)
                .find_matches_in_bold("<b>או</b><b>ר</b>", &[])
                .len(),
            1
        );
        assert_eq!(
            matcher("אור", &[], 0)
                .find_word_matches_in_bold("אור <h3>אור</h3>", &[])
                .len(),
            1
        );
        assert_eq!(
            matcher("אור", &[], 0)
                .find_matches_in_bold("<b>אור</b>ָ", &[])
                .len(),
            1
        );
    }

    #[test]
    fn script_tags_separate_words_and_keep_utf16_source_ranges() {
        let data = "😀 גוף<sup class=\"footnote-marker\">א</sup><i>הרי</i> זה";
        let units: Vec<u16> = data.encode_utf16().collect();
        let source = |m: &Match| String::from_utf16(&units[m.start..m.end]).unwrap();
        let found = matcher("הרי זה", &[], 0).find_matches(data, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(source(&found[0]), "הרי</i> זה");
        let found = matcher("גוף", &[], 0).find_matches(data, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].start, source(&found[0])), (3, "גוף".to_string()));
        assert!(matcher("אהרי", &[], 0).find_matches(data, &[]).is_empty());
        // A hanging letter inside a word stays part of it.
        let verse = "מְ<sup>נַ</sup>שֶּׁה";
        let found = matcher("מנשה", &[], 0).find_matches(verse, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].start, found[0].end),
            (0, verse.encode_utf16().count())
        );
    }

    #[test]
    fn hanging_letter_skips_transparent_tags_and_keeps_utf16_ranges() {
        for word in [
            "מ<b><sup>נ</sup></b>שה",
            "מ<sup>נ</sup><b>שה</b>",
            "מ<b><sub><i>נַ</i></sub></b>שה",
            "מ\u{200F}<sup>נ</sup>שה",
            "מ<sup>\u{200E}נ</sup>שה",
            "מ<sup>נ\u{034F}</sup>\u{2069}שה",
            "מ\u{2067}<b>\u{200E}<SUB>\u{034F}<i>נַ\u{2069}</i></SUB></b>\u{FEFF}שה",
        ] {
            let data = format!("😀 {word}");
            let found = matcher("מנשה", &[], 0).find_matches(&data, &[]);
            assert_eq!(found.len(), 1, "{data}");
            assert_eq!(found[0].start, 3);
            let units: Vec<u16> = data.encode_utf16().collect();
            let source = String::from_utf16(&units[found[0].start..found[0].end]).unwrap();
            assert_eq!(
                source.trim_end_matches("</b>"),
                word.trim_end_matches("</b>")
            );
        }
    }

    #[test]
    fn quote_free_twins_share_positions_and_source_offsets() {
        let plan = matcher("רמבם אמר", &[], 0);
        let found = plan.find_matches("רמב״ם אמר", &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word_ranges[0], Range { start: 0, end: 5 });
        assert!(matcher("רמבם רמבם", &[], 0)
            .find_matches("רמב״ם", &[])
            .is_empty());
    }

    #[test]
    fn transparent_punctuation_matches_index_tokens_and_whitespace_entities_break() {
        let plan = matcher("אמר משה", &[], 0);
        assert_eq!(plan.find_matches("א.מר&nbsp;משה", &[]).len(), 1);
        assert!(plan.find_matches("אמר&amp;משה", &[]).is_empty());
        assert_eq!(matcher("אב", &[], 0).find_matches("א&amp;ב", &[]).len(), 1);
    }

    #[test]
    fn malformed_markup_keeps_linear_scanning_and_valid_suffix_matches() {
        let plan = matcher("אמר משה", &[], 0);
        for marker in ['<', '&'] {
            let data = format!("{}אמר משה", marker.to_string().repeat(100_000));
            assert_eq!(plan.find_matches(&data, &[]).len(), 1);
        }
    }

    #[test]
    fn per_word_matches_sort_and_trim_overlaps() {
        let plan = matcher("אב אבג", &["חלק ממילה"], 0);
        let found = plan.find_word_matches("אבג אב אבג", &[]);
        assert_eq!(
            found.iter().map(|m| (m.start, m.end)).collect::<Vec<_>>(),
            vec![(0, 2), (4, 6), (7, 9)]
        );
    }

    #[test]
    fn oversized_query_does_not_panic_when_regex_exceeds_its_memory_limit() {
        let query = "א".repeat(100_000);
        assert!(build_display_highlight(
            &query,
            0,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            false
        )
        .is_none());
    }

    fn any_order_matcher(query: &str, enabled: &[&str], distance: u32) -> PreparedHighlightMatcher {
        build_display_highlight(
            query,
            distance,
            &HashMap::new(),
            &HashMap::new(),
            &options(query, enabled),
            true,
        )
        .unwrap()
        .matcher
    }

    #[test]
    fn any_order_matches_either_order_within_the_window() {
        let plan = any_order_matcher("משה אהרן", &[], 1);
        // Word ranges follow the text, not the query.
        assert_eq!(
            plan.find_matches("אהרן ומרים משה", &[]),
            vec![Match {
                start: 0,
                end: 14,
                word_ranges: vec![Range { start: 0, end: 4 }, Range { start: 11, end: 14 }]
            }]
        );
        assert_eq!(plan.find_matches("משה אהרן", &[]).len(), 1);
        assert!(plan.find_matches("אהרן ומרים ואלעזר משה", &[]).is_empty());
        assert!(matcher("משה אהרן", &[], 1)
            .find_matches("אהרן ומרים משה", &[])
            .is_empty());
    }

    #[test]
    fn any_order_gives_repeated_words_distinct_tokens_without_overlap() {
        let plan = any_order_matcher("אמר אמר", &[], 0);
        assert!(plan.find_matches("אמר רבי", &[]).is_empty());
        let found = plan.find_matches("אמר אמר אמר אמר", &[]);
        assert_eq!(
            found.iter().map(|m| (m.start, m.end)).collect::<Vec<_>>(),
            vec![(0, 7), (8, 15)]
        );
        // A quote-free twin shares its word's position: still one word.
        assert!(any_order_matcher("רמבם רמבם", &[], 3)
            .find_matches("רמב״ם", &[])
            .is_empty());
    }

    #[test]
    fn any_order_keeps_each_words_own_affix_window() {
        // As in the engine: a four-letter root takes at most three prefix letters.
        let plan = any_order_matcher("חייב להחזיר", &["קידומות"], 0);
        assert_eq!(plan.find_matches("ולהחזיר וחייב", &[]).len(), 1);
        assert!(plan.find_matches("להחזיר אבגדחייב", &[]).is_empty());
        assert!(plan
            .find_matches("אבגדחייב להחזיר", &[false, false])
            .is_empty());
        // The ordered phrase's outer words keep their own window too.
        let ordered = matcher("חייב להחזיר", &["קידומות"], 0);
        assert!(ordered.find_matches("אבגדחייב להחזיר", &[]).is_empty());
        assert_eq!(ordered.find_matches("בגדחייב להחזיר", &[]).len(), 1);
    }

    #[test]
    fn any_order_with_custom_spacing_stays_ordered() {
        let plan = build_display_highlight(
            "משה אהרן",
            0,
            &HashMap::from([("0-1".into(), "1".into())]),
            &HashMap::new(),
            &HashMap::new(),
            true,
        )
        .unwrap()
        .matcher;
        assert!(plan.find_matches("אהרן משה", &[]).is_empty());
        assert_eq!(plan.find_matches("משה ו אהרן", &[]).len(), 1);
    }

    #[test]
    fn each_token_is_matched_on_its_own_normalized_text() {
        let lines = [
            "ר' אמר רש\"י שבת ושבת רש\"י אמר שבת",
            "<b>אמר</b> שַׁבָּת אמ\u{05B8}ר&nbsp;\u{FB2A}בת",
            "אמר' \"שבת\" אמר ש'בת אמר שב\"ת",
        ];
        let found = |plan: &PreparedHighlightMatcher, boundaries: &[bool]| {
            lines
                .iter()
                .flat_map(|line| plan.find_matches(line, boundaries))
                .map(|m| {
                    let words = m.word_ranges.iter().map(|r| (r.start, r.end)).collect();
                    (m.start, m.end, words)
                })
                .collect::<Vec<(usize, usize, Vec<(usize, usize)>)>>()
        };
        let phrase = matcher("אמר שבת", &[], 0);
        let word = matcher("שבת", &["קידומות"], 0);
        assert_eq!(
            found(&phrase, &[]),
            vec![
                (26, 33, vec![(0, 3), (4, 7)]),
                (3, 18, vec![(0, 3), (8, 15)]),
                (19, 32, vec![(0, 4), (10, 13)]),
                (0, 9, vec![(0, 3), (6, 9)]),
                (11, 19, vec![(0, 3), (4, 8)]),
                (20, 28, vec![(0, 3), (4, 8)]),
            ]
        );
        assert_eq!(
            found(&word, &[]),
            vec![
                (12, 15, vec![(0, 3)]),
                (17, 20, vec![(0, 3)]),
                (30, 33, vec![(0, 3)]),
                (11, 18, vec![(0, 7)]),
                (29, 32, vec![(0, 3)]),
                (6, 9, vec![(0, 3)]),
                (15, 19, vec![(0, 4)]),
                (24, 28, vec![(0, 4)]),
            ]
        );
    }
}
