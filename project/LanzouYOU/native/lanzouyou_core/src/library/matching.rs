//! Query folding and ranking, ported from the Plus `LanzouCore.SearchQuery` /
//! `matchRankFolded` contract.
//!
//! Contract points that differ from a naive Rust port:
//! - Folding is `Locale.ROOT` lowercase only. There is no NFKC or other
//!   normalization step, so full-width forms stay distinct.
//! - Trimming follows Java `String.trim`, i.e. only code units `<= U+0020`.
//! - Term splitting uses Java regex `\s`, which is the ASCII whitespace set.
//! - "Whitespace" in the needle is `Character.isWhitespace`, which excludes
//!   NBSP, U+2007 and U+202F but includes U+3000. Value whitespace is never
//!   skipped; it counts as a gap.
//! - Gap counting uses UTF-16 indices so a surrogate pair advances by two,
//!   matching `String.indexOf` / `charCount` in Java.

#[derive(Clone, Debug)]
pub(crate) struct SearchQuery {
    /// Original caller text. Kept because the source-local API sends this
    /// verbatim to the server; the directory matcher uses `folded`.
    pub(crate) raw: String,
    pub(crate) folded: String,
    terms: Vec<String>,
    points: Vec<u32>,
    allowed_partial: usize,
    allowed_fuzzy: usize,
}

impl SearchQuery {
    /// Build the needle once per search. `str::to_lowercase` is used instead of
    /// a per-character mapping so contextual folds (e.g. Greek final sigma)
    /// match Java's `toLowerCase(Locale.ROOT)`.
    pub(crate) fn new(raw: &str) -> Self {
        let trimmed = java_trim(raw);
        let folded = if trimmed.is_empty() {
            String::new()
        } else {
            trimmed.to_lowercase()
        };
        let terms = split_search_terms(&folded);
        let mut points = Vec::new();
        for character in folded.chars() {
            let point = character as u32;
            if !is_java_whitespace(point) {
                points.push(point);
            }
        }
        let count = points.len();
        Self {
            raw: raw.to_owned(),
            folded,
            terms,
            points,
            allowed_partial: count.div_euclid(2).max(1),
            allowed_fuzzy: count.saturating_mul(2).max(3),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.folded.is_empty()
    }
}

/// Port of Java `String.trim`: strip leading and trailing code units that are
/// `<= ' '` (U+0020). This is deliberately narrower than Unicode whitespace.
pub(crate) fn java_trim(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && bytes[start] <= 0x20 {
        start += 1;
    }
    while end > start && bytes[end - 1] <= 0x20 {
        end -= 1;
    }
    // `start`/`end` land on ASCII boundaries, so slicing is always valid.
    &value[start..end]
}

/// Java whitespace is valid search input, including the ASCII term separators.
/// Other control characters remain outside the public search contract.
pub(crate) fn invalid_query_control(character: char) -> bool {
    character.is_control() && !is_java_whitespace(character as u32)
}

fn split_search_terms(value: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut start: Option<usize> = None;
    for (index, character) in value.char_indices() {
        if is_ascii_space(character) {
            if let Some(from) = start.take() {
                terms.push(value[from..index].to_owned());
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(from) = start {
        terms.push(value[from..].to_owned());
    }
    terms
}

/// Java regex `\s`: space, tab, newline, vertical tab, form feed, carriage return.
fn is_ascii_space(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r'
    )
}

/// `Character.isWhitespace` for the relevant code points. NBSP (U+00A0),
/// U+2007 and U+202F are non-whitespace; U+3000 is whitespace.
fn is_java_whitespace(point: u32) -> bool {
    matches!(
        point,
        0x0009..=0x000D
            | 0x001C..=0x001F
            | 0x0020
            | 0x1680
            | 0x2000..=0x2006
            | 0x2008..=0x200A
            | 0x2028
            | 0x2029
            | 0x205F
            | 0x3000
    )
}

/// Port of `matchRankFolded`. The supplied text must already be folded by the
/// caller; `SearchQuery` owns the folded needle. Returns `-1` when the value
/// does not match at this level, otherwise the rank (`0`, `1`, or `10 + gaps`).
pub(crate) fn match_rank_folded(folded_value: &str, query: &SearchQuery, level: u8) -> i32 {
    if query.is_empty() {
        return 0;
    }
    if folded_value.contains(query.folded.as_str()) {
        return 0;
    }
    let all_terms = query
        .terms
        .iter()
        .all(|term| folded_value.contains(term.as_str()));
    if all_terms {
        return 1;
    }
    if level == 0 {
        return -1;
    }
    let units = utf16_code_points(folded_value);
    let mut at = 0usize;
    let mut gaps = 0usize;
    for (slot, point) in query.points.iter().enumerate() {
        let Some(found) = find_code_point(&units, *point, at) else {
            return -1;
        };
        if slot > 0 {
            gaps += found - at;
        }
        at = found + utf16_len(*point);
    }
    let allowed = match level {
        1 => query.allowed_partial,
        2 => query.allowed_fuzzy,
        _ => usize::MAX,
    };
    if gaps > allowed {
        -1
    } else {
        10 + gaps as i32
    }
}

/// Code points paired with their UTF-16 start offset.
fn utf16_code_points(value: &str) -> Vec<(u32, usize)> {
    let mut units = Vec::with_capacity(value.chars().count());
    let mut offset = 0usize;
    for character in value.chars() {
        let point = character as u32;
        units.push((point, offset));
        offset += utf16_len(point);
    }
    units
}

fn utf16_len(point: u32) -> usize {
    if point > 0xFFFF {
        2
    } else {
        1
    }
}

fn find_code_point(units: &[(u32, usize)], point: u32, from: usize) -> Option<usize> {
    units
        .iter()
        .find(|(candidate, offset)| *candidate == point && *offset >= from)
        .map(|(_, offset)| *offset)
}

/// `indexOf`-based rank over a raw value: folds the value first.
pub(crate) fn match_rank(value: &str, query: &SearchQuery, level: u8) -> i32 {
    match_rank_folded(&value.to_lowercase(), query, level)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exact_contains_is_rank_zero() {
        let query = SearchQuery::new("Rust");
        assert_eq!(match_rank("rust editor", &query, 0), 0);
        assert_eq!(match_rank("RUST EDITOR", &query, 3), 0);
    }

    #[test]
    fn test_all_ascii_terms_is_rank_one_regardless_of_order() {
        let query = SearchQuery::new("editor rust");
        assert_eq!(match_rank("Rust Editor", &query, 0), 1);
    }

    #[test]
    fn test_level_zero_rejects_subsequence() {
        let query = SearchQuery::new("rt edit");
        assert_eq!(match_rank("Rust Editor", &query, 0), -1);
        assert_eq!(match_rank("Rust Editor", &query, 1), 13);
        assert_eq!(match_rank("Rust Editor", &query, 2), 13);
        assert_eq!(match_rank("Rust Editor", &query, 3), 13);
    }

    #[test]
    fn test_levels_gate_on_gap_budget() {
        // r@0 then s@2 adds one gap, t@3 adds none.
        let query = SearchQuery::new("rst");
        assert_eq!(match_rank("rust", &query, 1), 11);
        assert_eq!(match_rank("rzst", &query, 1), 11);
        // "abc" over "axxbxxc": gaps 2 + 2 = 4, over level 1's
        // floor(3/2)=1 budget but inside level 2's max(3, 6)=6.
        let wide = SearchQuery::new("abc");
        assert_eq!(match_rank("axxbxxc", &wide, 1), -1);
        assert_eq!(match_rank("axxbxxc", &wide, 2), 14);
    }

    #[test]
    fn test_level_three_allows_unlimited_gaps() {
        let query = SearchQuery::new("abc");
        let rank = match_rank(
            "a----------------------------------------b--------c",
            &query,
            3,
        );
        assert!(rank >= 10);
    }

    #[test]
    fn test_java_trim_only_strips_code_units_at_or_below_space() {
        assert_eq!(java_trim("  \t rust \r\n"), "rust");
        // U+3000 is whitespace to Rust but not to Java trim.
        assert_eq!(java_trim("\u{3000}rust\u{3000}"), "\u{3000}rust\u{3000}");
        // NBSP likewise survives.
        assert_eq!(java_trim("\u{a0}rust"), "\u{a0}rust");
    }

    #[test]
    fn test_value_whitespace_counts_as_gap() {
        let query = SearchQuery::new("ab");
        assert_eq!(match_rank("a\u{a0}b", &query, 1), 11);
        assert_eq!(match_rank("a\u{3000}b", &query, 1), 11);
        assert_eq!(match_rank("a\tb", &query, 1), 11);
    }

    #[test]
    fn test_needle_whitespace_is_dropped_by_java_whitespace() {
        // ASCII space splits terms, so both terms hit `ab` and rank 1 wins
        // before the subsequence path is reached.
        let ascii = SearchQuery::new("a b");
        assert_eq!(match_rank("ab", &ascii, 1), 1);
        // U+3000 is not an ASCII term separator but is Java whitespace, so the
        // single term cannot match and the point list collapses to "ab".
        let ideographic = SearchQuery::new("a\u{3000}b");
        assert_eq!(ideographic.terms, vec!["a\u{3000}b".to_owned()]);
        assert_eq!(match_rank("ab", &ideographic, 1), 10);
        // NBSP is not Java whitespace, so it stays in the point list and must
        // be matched literally.
        let nbsp = SearchQuery::new("a\u{a0}b");
        assert_eq!(match_rank("ab", &nbsp, 1), -1);
        // The value that really contains the NBSP is an exact contains hit.
        assert_eq!(match_rank("a\u{a0}b", &nbsp, 1), 0);
    }

    #[test]
    fn test_ascii_terms_only_split_on_ascii_space() {
        let query = SearchQuery::new("a\u{a0}b");
        // NBSP is not a separator under Java `\s`.
        assert_eq!(query.terms, vec!["a\u{a0}b".to_owned()]);
        let split = SearchQuery::new("a \u{000B}\u{000C} b");
        assert_eq!(split.terms, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn test_empty_query_matches_everything() {
        let query = SearchQuery::new("   ");
        assert!(query.is_empty());
        assert_eq!(match_rank("anything", &query, 0), 0);
    }

    #[test]
    fn test_gap_uses_utf16_units_for_surrogate_pairs() {
        // "a😀c": a@0, then c@3 UTF-16 units, so the gap is 3 - 1 = 2.
        let query = SearchQuery::new("ac");
        assert_eq!(match_rank("a😀c", &query, 2), 12);
        // A surrogate pair inside the needle advances `at` by two units, so
        // "😀xc" leaves a one-unit gap; a one-unit advance would report two.
        let astral = SearchQuery::new("😀c");
        assert_eq!(match_rank("😀xc", &astral, 2), 11);
    }

    #[test]
    fn test_full_width_is_not_folded_to_ascii() {
        let query = SearchQuery::new("rust");
        assert_eq!(match_rank("ｒｕｓｔ", &query, 3), -1);
    }

    #[test]
    fn test_locale_root_lower_handles_non_ascii_case() {
        let query = SearchQuery::new("ÄRGER");
        assert_eq!(match_rank("ärger", &query, 0), 0);
    }

    #[test]
    fn test_greek_final_sigma_folds_contextually() {
        // "ΟΣ" lowercases to "ος" with a final sigma under full-string folding.
        let query = SearchQuery::new("ΟΣ");
        assert_eq!(query.folded, "ος");
        assert_eq!(match_rank("ος", &query, 0), 0);
    }
}
