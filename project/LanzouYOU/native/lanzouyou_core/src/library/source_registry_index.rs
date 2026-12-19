//! Resolve catalog path and category selections to trusted directory targets.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    categories_match, normalize_categories, source_search::selected_nodes, SourceRegistry,
};
use crate::{
    error::{CoreError, CoreResult},
    library::{
        catalog::{trusted_operation_source_id, CatalogNodeKind},
        model::LibrarySource,
    },
};

impl SourceRegistry {
    /// Find repository containers selected directly or through cached children.
    /// This only inspects local state; the caller decides when to refresh them.
    pub(crate) fn index_repositories(&self, paths: &[String]) -> CoreResult<Vec<String>> {
        let nodes = self.all_catalog_nodes()?;
        let selected = selected_nodes(&nodes, paths)?;
        let by_id: BTreeMap<&str, _> = nodes.iter().map(|node| (node.id.as_str(), node)).collect();
        let mut urls = BTreeSet::new();
        for id in &selected {
            let mut current = id.as_str();
            while let Some(node) = by_id.get(current) {
                if node.kind == CatalogNodeKind::Repository {
                    urls.insert(node.share_url.clone());
                    break;
                }
                if node.parent_id.is_empty() {
                    break;
                }
                current = &node.parent_id;
            }
        }
        Ok(urls.into_iter().collect())
    }

    /// Paths select a union of subtrees. Category matches select their own
    /// subtrees; the resulting directory targets are the intersection.
    pub(crate) fn index_sources(
        &self,
        paths: &[String],
        categories: &[String],
    ) -> CoreResult<Vec<LibrarySource>> {
        let nodes = self.all_catalog_nodes()?;
        let selected = selected_nodes(&nodes, paths)?;

        // An unread repository has no projected children. Do not mistake that
        // absence for a completed index of its selected subtree.
        for node in &nodes {
            if selected.contains(&node.id) && node.kind == CatalogNodeKind::Repository {
                self.repository_local_folder(&node.id, 1)?;
            }
        }

        let labels = normalize_categories(categories.iter());
        let parents: BTreeMap<&str, &str> = nodes
            .iter()
            .map(|node| (node.id.as_str(), node.parent_id.as_str()))
            .collect();
        let category_roots: BTreeSet<&str> = if labels.is_empty() {
            BTreeSet::new()
        } else {
            nodes
                .iter()
                .filter(|node| categories_match(&node.categories, &labels))
                .map(|node| node.id.as_str())
                .collect()
        };

        let mut seen = BTreeSet::new();
        let mut sources = Vec::new();
        for node in &nodes {
            if node.kind != CatalogNodeKind::RemoteSource
                || !selected.contains(&node.id)
                || (!labels.is_empty()
                    && !has_labeled_ancestor(&node.id, &parents, &category_roots))
            {
                continue;
            }
            if node.error_code.is_some() {
                return Err(CoreError::new(
                    "source_unavailable",
                    "所选索引来源不可用",
                    true,
                ));
            }
            let target = self.merged_catalog_target(&node.id, None)?;
            if !target.is_folder || target.single_software {
                return Err(CoreError::invalid("所选索引目标不是目录"));
            }
            let share_url = if target.share_url.is_empty() {
                target.url
            } else {
                target.share_url
            };
            if share_url.is_empty() {
                return Err(CoreError::invalid("所选索引目录缺少分享地址"));
            }
            let source_id = trusted_operation_source_id(&target.source_id);
            if seen.insert((source_id.clone(), share_url.clone())) {
                sources.push(LibrarySource {
                    source_id,
                    title: target.title,
                    share_url,
                    password: target.password,
                });
            }
        }
        Ok(sources)
    }
}

fn has_labeled_ancestor<'a>(
    node_id: &'a str,
    parents: &BTreeMap<&'a str, &'a str>,
    selected: &BTreeSet<&'a str>,
) -> bool {
    let mut current = node_id;
    loop {
        if selected.contains(current) {
            return true;
        }
        match parents.get(current) {
            Some(parent) if !parent.is_empty() => current = parent,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_sources_intersects_path_union_with_labeled_container_descendants() {
        let root = tempfile::tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        let imported = registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:index-fixture","kind":1,"title":"Collection","members":[{"id":"folder","kind":3,"title":"Folder"},{"id":"inside","parent":"folder","kind":2,"title":"Inside","url":"https://www.lanzoux.com/binside","password":"fixture-code"},{"id":"outside","kind":2,"title":"Outside","url":"https://www.lanzoux.com/boutside"},{"id":"file","parent":"folder","kind":1,"title":"File","url":"https://www.lanzoux.com/ifile"}]}]}"#).unwrap();
        assert_eq!(imported.added, 1);
        registry
            .set_node_categories(1, "local:index-fixture::folder", vec!["Tools".into()])
            .unwrap();
        let paths = vec![
            "local:index-fixture::folder".to_owned(),
            "local:index-fixture::folder".to_owned(),
            "local:index-fixture::outside".to_owned(),
        ];
        let sources = registry
            .index_sources(&paths, &["Tools".to_owned()])
            .unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].share_url, "https://www.lanzoux.com/binside");
        assert_eq!(sources[0].password, "fixture-code");
        assert_eq!(
            sources[0].source_id,
            trusted_operation_source_id("local:index-fixture::inside")
        );
        crate::library::browse::validate_source(&sources[0]).unwrap();
        assert!(registry
            .index_sources(&["local:missing".to_owned()], &[])
            .is_err());
    }

    #[test]
    fn selected_uncached_repository_is_an_error_not_an_empty_index() {
        let root = tempfile::tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        let imported = registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"https://github.com/owner/lzpmarket-fixture","kind":4,"title":"Repository","url":"https://github.com/owner/lzpmarket-fixture"}]}"#).unwrap();
        assert_eq!(imported.added, 1);
        assert_eq!(
            registry
                .index_repositories(&["https://github.com/owner/lzpmarket-fixture".to_owned()])
                .unwrap(),
            vec!["https://github.com/owner/lzpmarket-fixture".to_owned()]
        );
        assert!(registry
            .index_repositories(&["local:missing".to_owned()])
            .is_err());
        let error = registry
            .index_sources(
                &["https://github.com/owner/lzpmarket-fixture".to_owned()],
                &[],
            )
            .unwrap_err();
        assert_eq!(error.code, "repository_cache_missing");
    }
}
