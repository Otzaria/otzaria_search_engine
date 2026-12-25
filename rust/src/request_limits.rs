//! Bounds on the work one search request may ask for.
//!
//! A page beyond these bounds fails with [`InvalidSearchArgument`] rather than being
//! cut short: a page has no partial flag, so a truncated page would read as complete.
//! `limit == 0` is a valid page: no hits, counts only.

use std::fmt;

/// Hits one page may ask for. The app asks for at most 5,000 (in-book) and pages its
/// 50,000-hit export 200 at a time.
pub(crate) const MAX_PAGE_LIMIT: u32 = 100_000;
/// The deepest hit a page may reach (`offset + limit`). Tantivy reserves room for twice
/// this many hits per segment, so it bounds the memory one ranked page can claim.
pub(crate) const MAX_PAGE_END: u64 = 1_000_000;
/// The highest external `max_expansions`: the term collection cap it may not lift.
pub(crate) const MAX_EXPANSIONS: u32 = crate::term_automaton::COLLECT_CAP as u32;
/// Words one string-API query may hold, and characters in one of its terms.
pub(crate) const MAX_QUERY_TERMS: usize = 4_096;
pub(crate) const MAX_TERM_CHARS: usize = 65_536;

/// A request argument outside its bound. Its message starts with
/// [`InvalidSearchArgument::MESSAGE_PREFIX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidSearchArgument {
    what: &'static str,
    value: u64,
    max: u64,
}

impl InvalidSearchArgument {
    pub(crate) const MESSAGE_PREFIX: &'static str = "invalid search argument";
}

impl fmt::Display for InvalidSearchArgument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} is {}, at most {} is allowed",
            Self::MESSAGE_PREFIX,
            self.what,
            self.value,
            self.max
        )
    }
}

impl std::error::Error for InvalidSearchArgument {}

/// A validated page: `offset..end` with `end - offset == limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Page {
    pub(crate) offset: usize,
    pub(crate) limit: usize,
    pub(crate) end: usize,
}

impl Page {
    pub(crate) fn new(limit: u32, offset: u32) -> Result<Self, InvalidSearchArgument> {
        let end = u64::from(offset) + u64::from(limit);
        if limit > MAX_PAGE_LIMIT {
            return Err(InvalidSearchArgument {
                what: "limit",
                value: limit.into(),
                max: MAX_PAGE_LIMIT.into(),
            });
        }
        // An empty page reaches no hit, however deep it starts.
        if limit > 0 && end > MAX_PAGE_END {
            return Err(InvalidSearchArgument {
                what: "offset + limit",
                value: end,
                max: MAX_PAGE_END,
            });
        }
        let size = |n: u64| usize::try_from(n).expect("page bounds fit in 32 bits");
        Ok(Self {
            offset: size(offset.into()),
            limit: size(limit.into()),
            end: size(end),
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.limit == 0
    }
}

/// `max_expansions` as a budget the term collection cap still bounds.
pub(crate) fn clamp_max_expansions(max_expansions: u32) -> u32 {
    max_expansions.min(MAX_EXPANSIONS)
}

/// The string API's raw terms, within [`MAX_QUERY_TERMS`] and [`MAX_TERM_CHARS`].
pub(crate) fn check_query_terms(terms: &[String]) -> Result<(), InvalidSearchArgument> {
    if terms.len() > MAX_QUERY_TERMS {
        return Err(InvalidSearchArgument {
            what: "the number of query terms",
            value: terms.len() as u64,
            max: MAX_QUERY_TERMS as u64,
        });
    }
    for term in terms {
        // Bytes bound chars from above: count chars only for a long term.
        if term.len() > MAX_TERM_CHARS && term.chars().count() > MAX_TERM_CHARS {
            return Err(InvalidSearchArgument {
                what: "a query term's length",
                value: term.chars().count() as u64,
                max: MAX_TERM_CHARS as u64,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(limit: u32, offset: u32) -> String {
        Page::new(limit, offset).unwrap_err().to_string()
    }

    #[test]
    fn pages_within_the_bounds_are_exact() {
        for (limit, offset) in [
            (0, 0),
            (0, u32::MAX),
            (1, 0),
            (20_000, 0),
            (100_000, 0),
            (100_000, 900_000),
            (1, 999_999),
        ] {
            let page = Page::new(limit, offset).unwrap();
            assert_eq!(page.limit as u64, u64::from(limit));
            assert_eq!(page.offset as u64, u64::from(offset));
            assert_eq!(page.end - page.offset, page.limit);
            assert_eq!(page.is_empty(), limit == 0);
        }
    }

    #[test]
    fn pages_beyond_the_bounds_fail_with_a_stable_message() {
        assert_eq!(
            rejected(100_001, 0),
            "invalid search argument: limit is 100001, at most 100000 is allowed"
        );
        assert!(rejected(u32::MAX, 0).contains("limit is 4294967295"));
        assert_eq!(
            rejected(2, 999_999),
            "invalid search argument: offset + limit is 1000001, at most 1000000 is allowed"
        );
        // offset + limit past u32::MAX: the sum would wrap a 32-bit usize.
        assert!(rejected(100_000, u32::MAX).contains("offset + limit is 4295067295"));
        assert!(rejected(1, u32::MAX).starts_with(InvalidSearchArgument::MESSAGE_PREFIX));
    }

    #[test]
    fn an_empty_page_is_valid_at_any_offset() {
        // No hit is asked for, so no depth is reached; the counts still are.
        let page = Page::new(0, u32::MAX).unwrap();
        assert!(page.is_empty());
        assert_eq!(page.offset, page.end);
    }

    #[test]
    fn max_expansions_cannot_lift_the_collection_cap() {
        assert_eq!(clamp_max_expansions(0), 0);
        assert_eq!(clamp_max_expansions(64), 64);
        assert_eq!(clamp_max_expansions(50_000), 50_000);
        assert_eq!(clamp_max_expansions(50_001), MAX_EXPANSIONS);
        assert_eq!(clamp_max_expansions(u32::MAX), MAX_EXPANSIONS);
    }

    #[test]
    fn query_terms_are_bounded_in_count_and_length() {
        assert!(check_query_terms(&[]).is_ok());
        assert!(check_query_terms(&vec!["א".into(); MAX_QUERY_TERMS]).is_ok());
        assert!(check_query_terms(&vec!["א".into(); MAX_QUERY_TERMS + 1]).is_err());
        // Two bytes a Hebrew letter: within the bound in chars, over it in bytes.
        assert!(check_query_terms(&["א".repeat(MAX_TERM_CHARS)]).is_ok());
        let long = check_query_terms(&["a".repeat(MAX_TERM_CHARS + 1)]).unwrap_err();
        assert!(long
            .to_string()
            .starts_with(InvalidSearchArgument::MESSAGE_PREFIX));
    }
}
