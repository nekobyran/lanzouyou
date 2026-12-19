//! Shared category contract for sources, members and catalog nodes.
//!
//! Name normalization (NFKC folding plus whitespace collapse) lives in the
//! single protocol module `lzpmarket_protocol`, which is also what the market
//! server and the Java `SourceCategories` helper implement. This module only
//! adds the registry-owned policy on top of that one normalizer: the reserved
//! automatic labels, the merge rule that keeps them undeletable, the automatic
//! classification applied from recognized link kinds, and OR matching used by
//! the category filter.

use crate::error::{CoreError, CoreResult};

pub(crate) use crate::lzpmarket_protocol::{normalize_categories, normalize_category};

/// Reserved automatic categories. They can never be renamed or deleted and are
/// the default quick-filter entries.
pub(crate) const LANZOU_CATEGORY: &str = "蓝奏云源";
pub(crate) const OTHER_CATEGORY: &str = "非蓝奏云源";

/// Upper bound on category names carried by a single node.
pub(crate) const MAX_CATEGORIES_PER_NODE: usize = 64;

/// Bit flags describing which reserved automatic categories a subtree contains.
pub(crate) struct CategoryKinds;

impl CategoryKinds {
    pub(crate) const LANZOU: u8 = 1;
    pub(crate) const OTHER: u8 = 2;
}

/// True when the label is one of the reserved automatic categories.
pub(crate) fn is_reserved(value: &str) -> bool {
    matches!(
        normalize_category(value).as_deref(),
        Some(LANZOU_CATEGORY | OTHER_CATEGORY)
    )
}

/// Rejects a user-supplied list that would rename or delete a reserved label.
///
/// The reserved labels may only be added or removed by the link classifier, so
/// a manual edit keeps them exactly where they are and folds in whatever the
/// caller supplied around them.
pub(crate) fn merge_manual(previous: &[String], requested: &[String]) -> Vec<String> {
    let mut combined = normalize_categories(requested.iter());
    for reserved in [LANZOU_CATEGORY, OTHER_CATEGORY] {
        if previous
            .iter()
            .any(|label| label.eq_ignore_ascii_case(reserved))
            && !combined
                .iter()
                .any(|label| label.eq_ignore_ascii_case(reserved))
        {
            combined.push(reserved.to_owned());
        }
    }
    combined
}

/// Applies the automatic reserved labels for a node that resolved to the given
/// recognized link kinds.
///
/// This mirrors the shared `SourceCategories.automatic` contract exactly: the
/// labels are normalized in place, a stale reserved label is dropped when its
/// kind is no longer present, and a missing reserved label is appended. User
/// labels therefore keep their author order and the reserved labels trail them.
pub(crate) fn apply_automatic(target: &mut Vec<String>, kinds: u8) {
    let mut labels = normalize_categories(target.iter());
    labels.retain(|label| {
        !(is_reserved(label)
            && ((label == LANZOU_CATEGORY && kinds & CategoryKinds::LANZOU == 0)
                || (label == OTHER_CATEGORY && kinds & CategoryKinds::OTHER == 0)))
    });
    if kinds & CategoryKinds::LANZOU != 0 && !labels.iter().any(|label| label == LANZOU_CATEGORY) {
        labels.push(LANZOU_CATEGORY.to_owned());
    }
    if kinds & CategoryKinds::OTHER != 0 && !labels.iter().any(|label| label == OTHER_CATEGORY) {
        labels.push(OTHER_CATEGORY.to_owned());
    }
    *target = labels;
}

/// OR matching used by the category filter: an empty selection matches every
/// node; otherwise a node matches when it owns any selected label.
pub(crate) fn matches(values: &[String], selected: &[String]) -> bool {
    let filters = normalize_categories(selected.iter());
    if filters.is_empty() {
        return true;
    }
    let owned = normalize_categories(values.iter());
    owned.iter().any(|value| {
        filters
            .iter()
            .any(|filter| value.eq_ignore_ascii_case(filter))
    })
}

/// Validates a stored category list and folds it into canonical form, returning
/// a parse error when the list itself is malformed (too many entries).
pub(crate) fn validated(values: &[String]) -> CoreResult<Vec<String>> {
    if values.len() > MAX_CATEGORIES_PER_NODE {
        return Err(CoreError::parse("分类数量超过 64 个"));
    }
    Ok(normalize_categories(values.iter()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_collapses_whitespace_and_drops_case_duplicates() {
        let labels = normalize_categories(["  工具  ", "工具", "Tools", "tools", "", "   "]);
        assert_eq!(labels, vec!["工具", "Tools"]);
    }

    #[test]
    fn test_reserved_labels_are_recognized_after_normalization() {
        assert!(is_reserved(" 蓝奏云源 "));
        assert!(is_reserved("非蓝奏云源"));
        assert!(!is_reserved("蓝奏"));
    }

    #[test]
    fn test_manual_edit_never_removes_reserved_labels() {
        let previous = vec![LANZOU_CATEGORY.to_owned(), "工具".to_owned()];
        let merged = merge_manual(&previous, &["辅助".to_owned()]);
        assert!(merged.iter().any(|label| label == LANZOU_CATEGORY));
        assert!(merged.iter().any(|label| label == "辅助"));
        assert!(!merged.iter().any(|label| label == "工具"));
    }

    #[test]
    fn test_automatic_labels_are_corrected_not_overridden_by_authors() {
        let mut labels = vec!["工具".to_owned(), OTHER_CATEGORY.to_owned()];
        apply_automatic(&mut labels, CategoryKinds::LANZOU);
        assert_eq!(labels, vec!["工具", LANZOU_CATEGORY]);
    }

    #[test]
    fn test_matching_is_or_and_empty_selection_matches_everything() {
        let owned = vec![LANZOU_CATEGORY.to_owned(), "工具".to_owned()];
        assert!(matches(&owned, &[]));
        assert!(matches(&owned, &["工具".to_owned()]));
        assert!(!matches(&owned, &["游戏".to_owned()]));
    }
}
