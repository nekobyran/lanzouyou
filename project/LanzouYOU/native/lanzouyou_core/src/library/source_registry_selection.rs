//! Trusted, local selected-source operations for sharing and v2 export.
use std::collections::BTreeSet;

use super::{
    source_content_key, RepositoryExportMode, RuleDocument, SourceRegistry, StoredSource,
    MAX_RULE_BYTES, RULE_VERSION,
};
use crate::{
    error::{CoreError, CoreResult},
    library::catalog::CatalogNodeKind,
};

impl SourceRegistry {
    pub(crate) fn source_share_lines(&self, ids: &[String]) -> CoreResult<Vec<String>> {
        if ids.is_empty() {
            return Err(CoreError::invalid("请选择来源"));
        }
        let nodes = self.all_catalog_nodes()?;
        let mut seen = BTreeSet::new();
        let mut lines = Vec::new();
        for id in ids {
            let node = nodes
                .iter()
                .find(|node| &node.id == id)
                .ok_or_else(|| CoreError::invalid("来源节点不存在"))?;
            let selected = if matches!(
                node.kind,
                CatalogNodeKind::Composite | CatalogNodeKind::Folder
            ) {
                let mut descendants = BTreeSet::from([id.clone()]);
                loop {
                    let count = descendants.len();
                    for child in &nodes {
                        if descendants.contains(&child.parent_id) {
                            descendants.insert(child.id.clone());
                        }
                    }
                    if descendants.len() == count {
                        break;
                    }
                }
                descendants
            } else {
                BTreeSet::from([id.clone()])
            };
            for item in nodes.iter().filter(|item| selected.contains(&item.id)) {
                let (url, code) = match item.kind {
                    CatalogNodeKind::Composite | CatalogNodeKind::Folder => continue,
                    CatalogNodeKind::Web | CatalogNodeKind::Repository => {
                        (item.share_url.clone(), String::new())
                    }
                    _ => {
                        let target = self.merged_catalog_target(&item.id, None)?;
                        (
                            if target.share_url.is_empty() {
                                target.url
                            } else {
                                target.share_url
                            },
                            target.password,
                        )
                    }
                };
                if url.is_empty() {
                    return Err(CoreError::invalid("来源缺少分享地址"));
                }
                let line = if code.is_empty() {
                    url
                } else {
                    format!("{url} {code}")
                };
                if seen.insert(line.clone()) {
                    lines.push(line);
                }
            }
        }
        Ok(lines)
    }

    pub(crate) fn selected_rule_sources(
        &self,
        ids: &[String],
        mode: Option<RepositoryExportMode>,
    ) -> CoreResult<Vec<StoredSource>> {
        let mut selected = BTreeSet::new();
        let mut sources = Vec::new();
        for id in ids {
            if !selected.insert(id.clone()) {
                continue;
            }
            if let Some(source) = self.overlay.sources.iter().find(|source| &source.id == id) {
                sources.push(source.clone());
            } else if self
                .baseline
                .registry_baseline_nodes()
                .iter()
                .any(|node| &node.id == id)
            {
                sources.push(self.builtin_rule(id)?);
            } else {
                return Err(CoreError::invalid("来源节点不存在"));
            }
        }
        self.resolve_repository_exports(sources, mode)
    }
}

pub(crate) fn serialize_selected_rules(
    mut sources: Vec<StoredSource>,
) -> CoreResult<(usize, Vec<u8>)> {
    let mut seen = BTreeSet::new();
    sources.retain(|source| seen.insert(source_content_key(source)));
    let count = sources.len();
    let mut bytes = serde_json::to_vec_pretty(&RuleDocument {
        version: RULE_VERSION,
        sources,
    })
    .map_err(|_| CoreError::new("internal_error", "来源规则序列化失败", false))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_RULE_BYTES {
        return Err(CoreError::invalid("来源规则文件不能超过 8 MiB"));
    }
    Ok((count, bytes))
}
