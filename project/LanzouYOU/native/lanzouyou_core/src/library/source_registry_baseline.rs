//! Category carriage for built-in catalog nodes.
//!
//! The packaged catalog is a static asset and is never rewritten. When an
//! explicit import carries a category payload for a node that already exists in
//! the built-in catalog, the categories are persisted here as an overlay keyed
//! by the node id instead of duplicating the node, so the top level stays
//! de-duplicated and the author's classification survives reopen and export.

use serde::{Deserialize, Serialize};

use super::categories;

/// One built-in node's persisted category list.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredBaselineCategory {
    pub(crate) node_id: String,
    #[serde(default)]
    pub(crate) categories: Vec<String>,
}

impl StoredBaselineCategory {
    pub(crate) fn new(node_id: String, categories: Vec<String>) -> Self {
        Self {
            node_id,
            categories,
        }
    }

    /// Unions one node's labels into this entry, preserving first-seen order and
    /// reporting whether anything actually changed so a repeat import stays
    /// idempotent instead of bumping the registry generation for nothing.
    pub(crate) fn absorb_labels(&mut self, labels: &[String]) -> bool {
        let mut combined = self.categories.clone();
        combined.extend(labels.iter().cloned());
        let merged = categories::normalize_categories(combined.iter());
        let changed = merged != self.categories;
        self.categories = merged;
        changed
    }
}

/// True when this overlay entry belongs to the given node alias. Built-in nodes
/// are addressed by node id, operation source id or share URL, so all three
/// aliases are matched.
pub(crate) fn matches_alias(
    entry: &StoredBaselineCategory,
    node_id: &str,
    source_id: &str,
    share_url: &str,
) -> bool {
    entry.node_id == node_id || entry.node_id == source_id || entry.node_id == share_url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_absorb_labels_unions_normalizes_and_reports_idempotence() {
        let mut entry =
            StoredBaselineCategory::new("remote:abc".to_owned(), vec!["工具".to_owned()]);
        let labels = ["工具".to_owned(), " 辅助 ".to_owned()];
        assert!(entry.absorb_labels(&labels));
        assert_eq!(entry.categories, vec!["工具", "辅助"]);
        // Re-applying the same labels changes nothing, so a duplicate-only
        // import must not look like a state change.
        assert!(!entry.absorb_labels(&labels));
        assert_eq!(entry.categories, vec!["工具", "辅助"]);
    }
}
