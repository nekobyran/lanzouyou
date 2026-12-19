//! Collect catalog selections using the canonical registry and browser traversal.
use super::{
    browse,
    catalog::{CatalogItemRef, CatalogNodeKind},
    catalog_actions, handle_registry,
    model::{LibraryCollectResult, LibraryItem, LibrarySource},
    source_registry, LibraryService,
};
use crate::{
    error::{CoreError, CoreResult},
    operation::OperationHandle,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogCollectTarget {
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    item_ref: Option<CatalogItemRef>,
}

pub(crate) fn collect(
    service: &LibraryService,
    root: &str,
    selections: Vec<CatalogCollectTarget>,
    recursive: bool,
    operation: Option<&OperationHandle>,
) -> CoreResult<LibraryCollectResult> {
    if selections.is_empty() || selections.len() > 1000 {
        return Err(CoreError::invalid("请选择 1 到 1000 个项目"));
    }
    let nodes = source_registry::with_registry(root, |registry| registry.all_catalog_nodes())?;
    let by_id: BTreeMap<_, _> = nodes.iter().map(|node| (node.id.as_str(), node)).collect();
    let mut pending = VecDeque::new();
    let mut selected_targets = Vec::new();
    for selected in selections {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let has_node = !selected.node_id.trim().is_empty();
        if has_node == selected.item_ref.is_some() {
            return Err(CoreError::invalid(
                "每个目标必须且只能包含 nodeId 或 itemRef",
            ));
        }
        if has_node {
            pending.push_back(selected.node_id);
        } else {
            selected_targets.push(service.catalog_target(
                root,
                String::new(),
                selected.item_ref,
            )?);
        }
    }
    let mut visited = BTreeSet::new();
    while let Some(id) = pending.pop_front() {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        if !visited.insert(id.clone()) {
            continue;
        }
        let node = by_id
            .get(id.as_str())
            .ok_or_else(|| CoreError::invalid("catalog nodeId 不存在"))?;
        if node.error_code.is_some() {
            return Err(CoreError::new("source_unavailable", "所选来源不可用", true));
        }
        match node.kind {
            CatalogNodeKind::Composite | CatalogNodeKind::Folder | CatalogNodeKind::Repository => {
                if node.kind == CatalogNodeKind::Repository {
                    source_registry::with_registry(root, |registry| {
                        registry.merged_local_source_folder(&node.id, 1)
                    })?;
                }
                for child in nodes.iter().filter(|child| child.parent_id == node.id) {
                    if recursive
                        || !matches!(
                            child.kind,
                            CatalogNodeKind::Composite
                                | CatalogNodeKind::Folder
                                | CatalogNodeKind::Repository
                        )
                    {
                        pending.push_back(child.id.clone());
                    }
                }
            }
            _ => selected_targets.push(service.catalog_target(root, id, None)?),
        }
    }
    let mut files = Vec::new();
    let mut roots = Vec::new();
    let mut sources = Vec::new();
    let mut source_targets = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for target in selected_targets {
        let identity = catalog_actions::catalog_target_identity(&target);
        if !seen.insert(identity) {
            continue;
        }
        if target.is_folder {
            let source_id = format!("collect_{}", sources.len());
            roots.push(LibraryItem {
                source_id: source_id.clone(),
                title: target.title.clone(),
                url: target.url.clone(),
                share_url: target.share_url.clone(),
                is_folder: true,
                ..LibraryItem::default()
            });
            sources.push(LibrarySource {
                source_id: source_id.clone(),
                title: target.title.clone(),
                share_url: target.url.clone(),
                password: target.password.clone(),
            });
            source_targets.insert(source_id, target);
        } else {
            let mut item = LibraryItem {
                title: target.title.clone(),
                url: target.url.clone(),
                share_url: target.share_url.clone(),
                ..LibraryItem::default()
            };
            LibraryService::mark_target_item(&mut item, &target);
            item.source_id = handle_registry::register(target)?;
            files.push(item);
        }
    }
    let mut scanned = 0;
    if !roots.is_empty() {
        let result = browse::collect_controlled(
            roots,
            sources,
            service.policy.clone(),
            service.limiter.clone(),
            recursive,
            operation,
        )?;
        scanned = result.folders_scanned;
        for mut item in result.files {
            if let Some(operation) = operation {
                operation.check_cancelled()?;
            }
            let parent = source_targets
                .get(&item.source_id)
                .ok_or_else(|| CoreError::invalid("收集文件缺少可信来源"))?;
            let url = if item.share_url.is_empty() {
                item.url.clone()
            } else {
                item.share_url.clone()
            };
            let target = handle_registry::HandleTarget {
                source_id: parent.source_id.clone(),
                title: item.title.clone(),
                url: item.url.clone(),
                share_url: url,
                is_folder: false,
                single_software: false,
                password: parent.password.clone(),
            };
            if seen.insert(catalog_actions::catalog_target_identity(&target)) {
                LibraryService::mark_target_item(&mut item, &target);
                item.source_id = handle_registry::register(target)?;
                files.push(item);
            }
        }
    }
    Ok(LibraryCollectResult {
        files,
        folders_scanned: scanned,
    })
}
