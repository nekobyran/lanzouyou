//! Path unions and source-only category search share the local catalog tree.
use std::collections::{HashMap, HashSet, VecDeque};

use super::{categories_match, normalize_categories, SourceRegistry};
use crate::{
    error::{CoreError, CoreResult},
    library::{
        catalog::{CatalogNode, CatalogNodeKind, CatalogSearchPlan},
        model::LibraryItem,
    },
};

pub(super) fn selected_nodes(
    nodes: &[CatalogNode],
    paths: &[String],
) -> CoreResult<HashSet<String>> {
    if paths.len() > 4096 {
        return Err(CoreError::invalid("catalog scopeIds 不能超过 4096 个"));
    }
    if paths.is_empty() {
        return Ok(nodes.iter().map(|node| node.id.clone()).collect());
    }
    let mut pending = VecDeque::new();
    for path in paths {
        let path = path.trim();
        if path.is_empty() || path.chars().count() > 4096 || path.chars().any(char::is_control) {
            return Err(CoreError::invalid("catalog scopeId 格式无效"));
        }
        let mut found = false;
        for node in nodes {
            if node.id == path
                || node.source_id == path
                || (!node.share_url.is_empty() && node.share_url == path)
            {
                pending.push_back(node.id.clone());
                found = true;
            }
        }
        if !found {
            return Err(CoreError::invalid("catalog scopeId 不存在"));
        }
    }
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for node in nodes {
        children.entry(&node.parent_id).or_default().push(&node.id);
    }
    let mut selected = HashSet::new();
    while let Some(parent) = pending.pop_front() {
        if !selected.insert(parent.clone()) {
            continue;
        }
        if let Some(children) = children.get(parent.as_str()) {
            pending.extend(children.iter().map(|child| (*child).to_owned()));
        }
    }
    Ok(selected)
}

impl SourceRegistry {
    pub(super) fn category_search_plan(
        &self,
        query: &str,
        paths: &[String],
        labels: &[String],
        level: u8,
    ) -> CoreResult<CatalogSearchPlan> {
        let nodes = self.all_catalog_nodes()?;
        let selected = selected_nodes(&nodes, paths)?;
        let labels = normalize_categories(labels.iter());
        let prepared = super::super::matching::SearchQuery::new(query);
        // Same single-character contract as the baseline and overlay paths:
        // only the title is inspected, never publisher/description/categories.
        let name_only = prepared.folded.chars().count() == 1;
        let mut items = Vec::new();
        for node in nodes {
            // Catalog nodes are authored sources and local composition members.
            // Files returned by a remote Browser never enter this tree.
            if !selected.contains(&node.id) || !categories_match(&node.categories, &labels) {
                continue;
            }
            let text = if name_only {
                node.title.clone()
            } else {
                format!(
                    "{}\n{}\n{}\n{}",
                    node.title,
                    node.publisher,
                    node.description,
                    node.categories.join(" ")
                )
            };
            if !prepared.is_empty() && !super::super::search::name_matches(&text, &prepared, level)
            {
                continue;
            }
            let catalog_identity = self.catalog_node_identity(&node)?;
            items.push(LibraryItem {
                catalog_node_id: node.id.clone(),
                catalog_kind: Some(node.kind),
                catalog_identity,
                source_id: node.id.clone(),
                title: node.title,
                url: node.share_url.clone(),
                share_url: node.share_url,
                icon_url: node.icon_url,
                source: node.publisher,
                description: node.description,
                folder_id: node.id,
                is_folder: matches!(
                    node.kind,
                    CatalogNodeKind::RemoteSource
                        | CatalogNodeKind::Folder
                        | CatalogNodeKind::Composite
                        | CatalogNodeKind::Repository
                ),
                categories: node.categories,
                ..LibraryItem::default()
            });
        }
        Ok(CatalogSearchPlan {
            sources: Vec::new(),
            local_items: items,
            canonical_source_ids: Default::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn category_search_includes_labeled_local_folder_member() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:labeled-folder","kind":1,"title":"Collection","members":[{"id":"folder","kind":3,"title":"Needle folder"}]}]}"#).unwrap();
        registry
            .set_node_categories(1, "local:labeled-folder::folder", vec!["工具".into()])
            .unwrap();

        let plan = registry
            .category_search_plan(
                "needle",
                &["local:labeled-folder".into()],
                &["工具".into()],
                0,
            )
            .unwrap();
        assert!(plan.sources.is_empty());
        assert_eq!(plan.local_items.len(), 1);
        assert_eq!(plan.local_items[0].title, "Needle folder");
        assert!(plan.local_items[0].is_folder);
        let json = serde_json::to_value(&plan.local_items[0]).unwrap();
        assert_eq!(json["catalogNodeId"], "local:labeled-folder::folder");
        assert_eq!(json["catalogKind"], "folder");
    }

    #[test]
    fn category_and_nested_path_filters_return_only_local_authored_sources() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:category-gate","kind":1,"title":"Collection","members":[{"id":"folder","kind":3,"title":"Folder"},{"id":"one","parent":"folder","kind":1,"title":"Needle one","url":"https://www.lanzoux.com/icategory-one"},{"id":"two","kind":1,"title":"Needle two","url":"https://www.lanzoux.com/icategory-two"}]}]}"#).unwrap();
        registry
            .set_node_categories(1, "local:category-gate::one", vec!["工具".into()])
            .unwrap();
        registry
            .set_node_categories(2, "local:category-gate::two", vec!["工具".into()])
            .unwrap();
        let plan = registry
            .category_search_plan(
                "needle",
                &["local:category-gate::folder".into()],
                &["工具".into()],
                3,
            )
            .unwrap();
        assert!(plan.sources.is_empty());
        assert_eq!(plan.local_items.len(), 1);
        assert_eq!(plan.local_items[0].title, "Needle one");
        let union = registry
            .category_search_plan(
                "needle",
                &[
                    "local:category-gate::folder".into(),
                    "local:category-gate::two".into(),
                ],
                &["工具".into()],
                3,
            )
            .unwrap();
        assert_eq!(union.local_items.len(), 2);
        assert!(registry
            .category_search_plan("needle", &["missing".into()], &["工具".into()], 3)
            .is_err());
    }

    /// Category search shares the four-level matcher and the single-character
    /// title-only rule with baseline/overlay search.
    #[test]
    fn category_search_plan_uses_the_same_levels_and_title_only_single_char_rule() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry
            .import_rules_bytes(
                0,
                r#"{"version":2,"sources":[{"v":2,"id":"local:category-levels","kind":1,"title":"Collection","members":[{"id":"one","kind":1,"title":"Rust Tool","url":"https://www.lanzoux.com/icategory-one"},{"id":"two","kind":1,"title":"Other","description":"工具笔记","url":"https://www.lanzoux.com/icategory-two"}]}]}"#.as_bytes(),
            )
            .unwrap();
        registry
            .set_node_categories(1, "local:category-levels::one", vec!["工具".into()])
            .unwrap();
        registry
            .set_node_categories(2, "local:category-levels::two", vec!["工具".into()])
            .unwrap();

        let scope = vec!["local:category-levels".to_owned()];
        // ASCII terms and exact contains match at level 0; subsequence needs level 1.
        assert_eq!(
            registry
                .category_search_plan("tool rust", &scope, &["工具".into()], 0)
                .unwrap()
                .local_items
                .len(),
            1
        );
        assert!(registry
            .category_search_plan("rs", &scope, &["工具".into()], 0)
            .unwrap()
            .local_items
            .is_empty());
        assert_eq!(
            registry
                .category_search_plan("rs", &scope, &["工具".into()], 1)
                .unwrap()
                .local_items
                .len(),
            1
        );
        // `具` is only in the description/categories corpus, so the one-character
        // rule must not return it.
        assert!(registry
            .category_search_plan("具", &scope, &["工具".into()], 3)
            .unwrap()
            .local_items
            .is_empty());
        assert_eq!(
            registry
                .category_search_plan("工具", &scope, &["工具".into()], 0)
                .unwrap()
                .local_items
                .len(),
            2
        );
    }
}
