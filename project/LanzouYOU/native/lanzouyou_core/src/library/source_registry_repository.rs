//! A repository is one persisted container; its contents remain in the shared
//! complete repository cache. The projection below is local and deterministic.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    catalog_overlay::{member_node, member_target, overlay_member_id, source_node},
    validate_stored_source, with_registry, RuleDocument, SourceRegistry, StoredSource,
    MAX_NODE_CATEGORY_OVERRIDES, MAX_USER_SOURCES, RULE_VERSION,
};
use crate::{
    error::{CoreError, CoreResult},
    library::{
        catalog::{CatalogNode, CatalogNodeKind, CatalogTarget},
        handle_registry,
        model::{LibraryFolder, LibraryItem, LibrarySourceKind},
    },
    lzpmarket::{cached_repository_sources, canonical_target, RepositoryMetadata},
};

pub(crate) struct RepositoryProjection {
    pub(crate) container_id: String,
    pub(crate) source: StoredSource,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepositoryExportMode {
    Static,
    GithubLink,
}

/// Called only after the client has completed its read. Only the container's
/// metadata is persisted here; the source document is never duplicated.
pub(crate) fn register_market_repository(
    storage_root: &str,
    expected_generation: u64,
    github_url: &str,
    metadata: &RepositoryMetadata,
) -> CoreResult<Value> {
    let target = canonical_target(github_url)?;
    let sources = cached_sources(storage_root, &target.canonical)?;
    let source = StoredSource {
        v: RULE_VERSION,
        id: target.canonical.clone(),
        kind: 4,
        title: metadata.title.clone(),
        url: target.canonical.clone(),
        password: String::new(),
        searchable: true,
        error: String::new(),
        publisher: metadata.publisher.clone(),
        avatar: metadata.resolved_avatar(&target)?,
        icon: metadata.asset_url(&target.raw_root, &metadata.icon)?,
        repository_version: metadata.version.clone(),
        repository_version_mode: metadata.version_mode.clone(),
        description: metadata.description.clone(),
        child_directory: false,
        origin_path: String::new(),
        origin_url: String::new(),
        parent_id: String::new(),
        overlay: true,
        metadata_override: false,
        categories: super::normalize_categories(metadata.categories.iter()),
        members: Vec::new(),
    };
    with_registry(storage_root, |registry| {
        registry.ensure_generation(expected_generation)?;
        let mut next = registry.overlay.clone();
        let mut source = source;
        validate_stored_source(&mut source)?;
        let added = if let Some(existing) = next.sources.iter_mut().find(|old| old.id == source.id)
        {
            *existing = source;
            false
        } else {
            if next.sources.len() >= MAX_USER_SOURCES {
                return Err(CoreError::invalid("来源数量超过 4096 个"));
            }
            next.sources.push(source);
            true
        };
        next.generation += 1;
        registry.commit(next)?;
        Ok(json!({
            "generation": registry.overlay.generation,
            "sourceId": target.canonical,
            "added": added,
            "sourceCount": sources.len(),
        }))
    })
}

fn cached_sources(storage_root: &str, github_url: &str) -> CoreResult<Vec<StoredSource>> {
    let bytes = cached_repository_sources(storage_root, github_url)?.ok_or_else(|| {
        CoreError::new(
            "repository_cache_missing",
            "请先完整读取该 GitHub 仓库",
            true,
        )
    })?;
    super::validate_market_source_bytes(&bytes)?;
    let document: RuleDocument =
        serde_json::from_slice(&bytes).map_err(|_| CoreError::parse("仓库缓存不是 v2 源文档"))?;
    Ok(document.sources)
}

impl SourceRegistry {
    pub(crate) fn resolve_repository_exports(
        &self,
        sources: Vec<StoredSource>,
        mode: Option<RepositoryExportMode>,
    ) -> CoreResult<Vec<StoredSource>> {
        let repository_count = sources.iter().filter(|source| source.kind == 4).count();
        if repository_count > 0 && mode.is_none() {
            return Err(CoreError::new(
                "export_choice_required",
                "请选择静态保存仓库内容或保留 GitHub 链接",
                false,
            )
            .with_details(
                json!({"choices":["static","github_link"],"repositoryCount":repository_count}),
            ));
        }
        let mut output = Vec::new();
        let mut ids = std::collections::HashSet::new();
        for source in sources {
            let selected = if source.kind == 4 && matches!(mode, Some(RepositoryExportMode::Static))
            {
                self.repository_static_sources(&source)?
            } else {
                vec![source]
            };
            for source in selected {
                if ids.insert(source.id.clone()) {
                    output.push(source);
                }
            }
        }
        Ok(output)
    }

    /// Used by explicit static export. IDs stay in their original v2 identity
    /// space, rather than leaking the catalog's namespaced navigation IDs.
    pub(crate) fn repository_static_sources(
        &self,
        source: &StoredSource,
    ) -> CoreResult<Vec<StoredSource>> {
        let mut sources = cached_sources(&self.root.to_string_lossy(), &source.url)?;
        for original in &mut sources {
            let mut projected = original.clone();
            projected.id = format!(
                "{}::source::{}",
                source.id,
                URL_SAFE_NO_PAD.encode(original.id.as_bytes())
            );
            original.categories = self.node_labels(&source_node(&projected));
            for member in &mut original.members {
                member.categories = self.node_labels(&member_node(&projected, member));
            }
        }
        Ok(sources)
    }

    pub(crate) fn repository_projection(
        &self,
        node_id: Option<&str>,
    ) -> CoreResult<Vec<RepositoryProjection>> {
        let mut output = Vec::new();
        for container in self
            .overlay
            .sources
            .iter()
            .filter(|source| source.kind == 4)
        {
            if node_id.is_some_and(|id| {
                id != container.id && !id.starts_with(&format!("{}::source::", container.id))
            }) {
                continue;
            }
            // Imported links can exist before a complete read. They remain a
            // visible container, and entering it reports the missing cache.
            let Some(bytes) =
                cached_repository_sources(&self.root.to_string_lossy(), &container.url)?
            else {
                continue;
            };
            let document: RuleDocument = serde_json::from_slice(&bytes)
                .map_err(|_| CoreError::parse("仓库缓存不是 v2 源文档"))?;
            for mut source in document.sources {
                validate_stored_source(&mut source)?;
                source.id = format!(
                    "{}::source::{}",
                    container.id,
                    URL_SAFE_NO_PAD.encode(source.id.as_bytes())
                );
                output.push(RepositoryProjection {
                    container_id: container.id.clone(),
                    source,
                });
            }
        }
        Ok(output)
    }

    pub(crate) fn repository_catalog_nodes(&self) -> CoreResult<Vec<CatalogNode>> {
        Ok(projection_nodes(&self.repository_projection(None)?))
    }

    pub(crate) fn repository_target(&self, node_id: &str) -> CoreResult<Option<CatalogTarget>> {
        if self
            .overlay
            .sources
            .iter()
            .any(|source| source.kind == 4 && source.id == node_id)
        {
            return Err(local_target_error());
        }
        projection_target(&self.repository_projection(Some(node_id))?, node_id)
    }

    pub(crate) fn repository_local_folder(
        &self,
        node_id: &str,
        page: u32,
    ) -> CoreResult<Option<LibraryFolder>> {
        let container = self
            .overlay
            .sources
            .iter()
            .find(|source| source.kind == 4 && source.id == node_id);
        if let Some(container) = container {
            // Make the entry error actionable instead of displaying an empty
            // directory for a repository that has never been read.
            cached_sources(&self.root.to_string_lossy(), &container.url)?;
        }
        let projection = self.repository_projection(Some(node_id))?;
        let mut nodes = projection_nodes(&projection);
        for node in &mut nodes {
            node.categories = self.node_labels(node);
        }
        let selected = container
            .map(source_node)
            .or_else(|| nodes.iter().find(|node| node.id == node_id).cloned());
        let Some(selected) = selected else {
            return Ok(None);
        };
        if !matches!(
            selected.kind,
            CatalogNodeKind::Repository | CatalogNodeKind::Composite | CatalogNodeKind::Folder
        ) {
            return Ok(None);
        }
        if page == 0 || page > 1_000 {
            return Err(CoreError::invalid("catalog browse page 必须为 1-1000"));
        }
        let children = nodes
            .iter()
            .filter(|node| node.parent_id == node_id)
            .collect::<Vec<_>>();
        let start = (page as usize - 1) * 50;
        let end = (start + 50).min(children.len());
        let mut items = Vec::new();
        for node in children.get(start..end).unwrap_or(&[]) {
            let local = matches!(
                node.kind,
                CatalogNodeKind::Repository
                    | CatalogNodeKind::Composite
                    | CatalogNodeKind::Folder
                    | CatalogNodeKind::Web
            );
            let source_id = if local {
                node.id.clone()
            } else {
                let target = projection_target(&projection, &node.id)?
                    .ok_or_else(|| CoreError::parse("仓库项目目标缺失"))?;
                handle_registry::register(target)?
            };
            items.push(LibraryItem {
                catalog_node_id: node.id.clone(),
                catalog_kind: Some(node.kind),
                catalog_identity: self.catalog_node_identity(node)?,
                source_id,
                title: node.title.clone(),
                url: if local && node.kind != CatalogNodeKind::Web {
                    String::new()
                } else {
                    node.share_url.clone()
                },
                share_url: node.share_url.clone(),
                size: node.size.clone(),
                time: node.time.clone(),
                icon_url: node.icon_url.clone(),
                source: node.publisher.clone(),
                description: node.description.clone(),
                // Local navigation uses catalog_browse{nodeId: folderId}.
                folder_id: node.id.clone(),
                is_folder: matches!(
                    node.kind,
                    CatalogNodeKind::Repository
                        | CatalogNodeKind::Composite
                        | CatalogNodeKind::Folder
                        | CatalogNodeKind::RemoteSource
                ),
                indexed: false,
                categories: node.categories.clone(),
                ..LibraryItem::default()
            });
        }
        Ok(Some(LibraryFolder {
            source_id: selected.id.clone(),
            kind: LibrarySourceKind::Directory,
            title: selected.title,
            publisher: selected.publisher,
            avatar_url: selected.avatar_url,
            description: selected.description,
            save_url: String::new(),
            url: String::new(),
            folder_id: selected.id,
            page,
            has_more: end < children.len(),
            next_page_ready_at_ms: 0,
            remote_search: false,
            items,
            api_folder_count: 0,
        }))
    }

    pub(crate) fn set_repository_node_categories(
        &mut self,
        expected_generation: u64,
        node_id: &str,
        requested: &[String],
    ) -> CoreResult<Option<super::MutationResult>> {
        let nodes = projection_nodes(&self.repository_projection(Some(node_id))?);
        let Some(node) = nodes.iter().find(|node| node.id == node_id) else {
            return Ok(None);
        };
        self.ensure_generation(expected_generation)?;
        let labels = super::categories::validated(requested)?;
        let labels = super::merge_manual(&self.node_labels(node), &labels);
        let mut next = self.overlay.clone();
        if let Some(entry) = next
            .baseline_categories
            .iter_mut()
            .find(|entry| entry.node_id == node_id)
        {
            entry.categories = labels;
        } else {
            if next.baseline_categories.len() >= MAX_NODE_CATEGORY_OVERRIDES {
                return Err(CoreError::invalid("节点分类覆盖超过 200000 项"));
            }
            next.baseline_categories
                .push(super::StoredBaselineCategory::new(
                    node_id.to_owned(),
                    labels,
                ));
        }
        next.generation += 1;
        self.commit(next)?;
        Ok(Some(self.mutation()))
    }
}

fn projection_nodes(projection: &[RepositoryProjection]) -> Vec<CatalogNode> {
    let mut nodes = Vec::new();
    for entry in projection {
        let mut node = source_node(&entry.source);
        node.parent_id = entry.container_id.clone();
        nodes.push(node);
        nodes.extend(
            entry
                .source
                .members
                .iter()
                .map(|member| member_node(&entry.source, member)),
        );
    }
    nodes
}

fn projection_target(
    projection: &[RepositoryProjection],
    node_id: &str,
) -> CoreResult<Option<CatalogTarget>> {
    for entry in projection {
        let source = &entry.source;
        if source.id == node_id {
            return match source.kind {
                1 | 4 => Err(local_target_error()),
                3 => Err(CoreError::new(
                    "web_source_requires_browser",
                    "网页源请使用 Web 页面打开",
                    false,
                )),
                _ => Ok(Some(CatalogTarget {
                    source_id: source.id.clone(),
                    title: source.title.clone(),
                    url: source.url.clone(),
                    share_url: source.url.clone(),
                    is_folder: source.kind == 0,
                    single_software: source.kind == 2,
                    password: source.password.clone(),
                })),
            };
        }
        if let Some(member) = source
            .members
            .iter()
            .find(|member| overlay_member_id(source, member) == node_id)
        {
            if member.kind == 3 {
                return Err(local_target_error());
            }
            return Ok(Some(member_target(source, member)));
        }
    }
    Ok(None)
}

fn local_target_error() -> CoreError {
    CoreError::new(
        "local_catalog_container",
        "请通过二级目录打开此本地容器",
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lzpmarket::{MarketStore, RepositoryTarget, Transport};
    use crate::lzpmarket_protocol;
    use tempfile::tempdir;

    struct FixtureTransport;
    const URL: &str = "https://github.com/owner/lzpmarket-fixture";
    fn source_document() -> Vec<u8> {
        serde_json::to_vec(&json!({"version":2,"sources":[
            {"v":2,"id":"https://www.lanzoux.com/bfixture","kind":0,"url":"https://www.lanzoux.com/bfixture","title":"Remote","password":"fixture-code","searchable":true,"categories":["工具"]},
            {"v":2,"id":"local:fixture","kind":1,"title":"Local","members":[
                {"kind":3,"id":"nested","title":"Nested"},
                {"kind":1,"id":"one","parent":"nested","url":"https://www.lanzoux.com/ione","password":"secret-one","title":"One","categories":["辅助"]},
                {"kind":1,"id":"two","url":"https://www.lanzoux.com/itwo","title":"Two"}
            ]}
        ]})).unwrap()
    }
    impl Transport for FixtureTransport {
        fn get(
            &self,
            url: &str,
            _limit: usize,
            _fresh: bool,
            validate: &dyn Fn(&[u8]) -> CoreResult<()>,
        ) -> CoreResult<Vec<u8>> {
            if url.ends_with("lzpmarket.json") {
                let bytes = br#"{"schema":1,"name":"lzpmarket-fixture","title":"Fixture","version":"1.0.0","versionMode":"semantic","publisher":"Author","icon":"assets/icon.png"}"#.to_vec();
                validate(&bytes)?;
                return Ok(bytes);
            }
            if url.ends_with("sources.lzp") {
                let bytes = lzpmarket_protocol::encode(&source_document())?;
                validate(&bytes)?;
                return Ok(bytes);
            }
            if url.ends_with("README.md") {
                let bytes = b"# Fixture".to_vec();
                validate(&bytes)?;
                return Ok(bytes);
            }
            panic!("unexpected request {url}");
        }
    }
    fn seed(root: &str) -> RepositoryMetadata {
        let target: RepositoryTarget = canonical_target(URL).unwrap();
        let store = MarketStore::open(root, Box::new(FixtureTransport)).unwrap();
        store.read(&target, true).unwrap();
        let bytes = FixtureTransport
            .get(
                &format!("{}lzpmarket.json", target.raw_root),
                512 * 1024,
                false,
                &|bytes| RepositoryMetadata::parse(bytes, &target).map(|_| ()),
            )
            .unwrap();
        RepositoryMetadata::parse(&bytes, &target).unwrap()
    }

    #[test]
    fn repository_remote_local_probe_continues_to_authoritative_target() {
        let root = tempdir().unwrap();
        let root_text = root.path().to_str().unwrap();
        let metadata = seed(root_text);
        register_market_repository(root_text, 0, URL, &metadata).unwrap();
        let registry = SourceRegistry::open(root.path()).unwrap();
        let nodes = registry.repository_catalog_nodes().unwrap();
        let remote = nodes.iter().find(|node| node.title == "Remote").unwrap();

        assert!(matches!(
            registry.merged_local_source_folder(&remote.id, 1),
            Ok(None)
        ));
        let target = registry.repository_target(&remote.id).unwrap().unwrap();
        assert_eq!(target.source_id, remote.id);
        assert_eq!(target.url, "https://www.lanzoux.com/bfixture");
        assert_eq!(target.password, "fixture-code");
        assert!(registry
            .merged_local_source_folder("unknown-node", 1)
            .is_err());
        assert!(registry
            .merged_local_source_folder(&format!("{URL}::source::missing"), 1)
            .is_err());
    }

    #[test]
    fn subscription_remote_source_uses_valid_operation_identity_for_browse_and_search() {
        let root = tempdir().unwrap();
        let root_text = root.path().to_str().unwrap();
        let metadata = seed(root_text);
        register_market_repository(root_text, 0, URL, &metadata).unwrap();
        let registry = SourceRegistry::open(root.path()).unwrap();
        let nodes = registry.repository_catalog_nodes().unwrap();
        let remote = nodes.iter().find(|node| node.title == "Remote").unwrap();
        let target = registry.repository_target(&remote.id).unwrap().unwrap();
        let handle = handle_registry::register(target.clone()).unwrap();
        assert_eq!(target.source_id, remote.id);
        assert_eq!(target.url, "https://www.lanzoux.com/bfixture");
        assert_eq!(target.password, "fixture-code");
        let item_ref = crate::library::CatalogItemRef {
            source_id: handle.clone(),
            title: "presentation".into(),
            url: "https://example.com/untrusted".into(),
            share_url: String::new(),
            folder_id: String::new(),
            is_folder: true,
        };
        let resolved = registry.merged_catalog_target("", Some(&item_ref)).unwrap();
        assert_eq!(resolved.source_id, remote.id);
        assert_eq!(resolved.url, target.url);
        assert_eq!(resolved.password, target.password);
        let plan = registry
            .merged_search_plan_for_kind(
                "tool",
                std::slice::from_ref(&remote.id),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert_eq!(plan.sources.len(), 1);
        crate::library::browse::validate_source(&plan.sources[0])
            .expect("remote search source identity");
        assert_eq!(
            plan.canonical_source_ids.get(&plan.sources[0].source_id),
            Some(&remote.id)
        );
        assert_eq!(plan.sources[0].share_url, target.url);
        assert_eq!(plan.sources[0].password, target.password);
        let repeated = registry
            .merged_search_plan_for_kind(
                "tool",
                std::slice::from_ref(&remote.id),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert_eq!(plan.sources[0].source_id, repeated.sources[0].source_id);
        let scoped = registry
            .merged_search_plan_for_kind(
                "tool",
                &[handle],
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert_eq!(scoped.sources.len(), 1);
        crate::library::browse::validate_source(&scoped.sources[0])
            .expect("remote handle scope identity");
        assert_eq!(
            scoped
                .canonical_source_ids
                .get(&scoped.sources[0].source_id),
            Some(&remote.id)
        );
        assert_eq!(scoped.sources[0].source_id, plan.sources[0].source_id);
        assert_eq!(scoped.sources[0].share_url, target.url);
        assert_eq!(scoped.sources[0].password, target.password);
    }

    #[test]
    fn subscription_maximum_author_id_has_stable_valid_search_operation_identity() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        let author_id = "🦊".repeat(256);
        let mut source: StoredSource = serde_json::from_value(json!({
            "v": 2, "id": author_id, "kind": 0, "title": "Long",
            "url": "https://www.lanzoux.com/bfixture", "searchable": true
        }))
        .unwrap();
        validate_stored_source(&mut source).unwrap();
        let repository = format!("https://github.com/{}/{}", "a".repeat(64), "b".repeat(128));
        assert_eq!(canonical_target(&repository).unwrap().canonical, repository);
        source.id = format!(
            "{}::source::{}",
            repository,
            URL_SAFE_NO_PAD.encode(author_id.as_bytes())
        );
        let node_id = source.id.clone();
        assert!(node_id.len() > 1024);
        registry.overlay.sources.push(source);
        let first = registry
            .merged_search_plan_for_kind(
                "tool",
                std::slice::from_ref(&node_id),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        let second = registry
            .merged_search_plan_for_kind(
                "tool",
                std::slice::from_ref(&node_id),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert_eq!(first.sources.len(), 1);
        crate::library::browse::validate_source(&first.sources[0])
            .expect("maximum supported identity");
        assert_eq!(first.sources[0].source_id, second.sources[0].source_id);
        assert_eq!(
            first.canonical_source_ids.get(&first.sources[0].source_id),
            Some(&node_id)
        );
    }

    #[test]
    fn subscription_is_one_container_with_stable_nested_ids_and_credentials() {
        let root = tempdir().unwrap();
        let root_text = root.path().to_str().unwrap();
        let metadata = seed(root_text);
        let result = register_market_repository(root_text, 0, URL, &metadata).unwrap();
        assert_eq!(result["sourceCount"], 2);
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        assert_eq!(registry.overlay.sources.len(), 1);
        assert!(registry.overlay.sources[0].members.is_empty());
        assert_eq!(
            registry.overlay.sources[0].avatar,
            "https://github.com/owner.png?size=96"
        );
        assert!(registry.overlay.sources[0]
            .icon
            .ends_with("assets/icon.png"));
        assert!(registry.repository_target(URL).is_err());
        let nodes = registry.repository_catalog_nodes().unwrap();
        assert_eq!(nodes.iter().filter(|node| node.parent_id == URL).count(), 2);
        let nested = nodes.iter().find(|node| node.title == "Nested").unwrap();
        let one = nodes.iter().find(|node| node.title == "One").unwrap();
        assert_eq!(one.parent_id, nested.id);
        assert_eq!(
            registry
                .repository_target(&one.id)
                .unwrap()
                .unwrap()
                .password,
            "secret-one"
        );
        let folder = registry
            .repository_local_folder(&nested.id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(folder.items.len(), 1);
        assert_eq!(folder.items[0].title, "One");
        assert_eq!(
            handle_registry::resolve(&folder.items[0].source_id)
                .unwrap()
                .password,
            "secret-one"
        );
        registry
            .set_repository_node_categories(1, &one.id, &["分类覆盖".to_owned()])
            .unwrap()
            .unwrap();
        let edited = registry
            .repository_local_folder(&nested.id, 1)
            .unwrap()
            .unwrap();
        assert!(edited.items[0].categories.contains(&"分类覆盖".to_owned()));
        assert!(!edited.items[0].categories.contains(&"辅助".to_owned()));
        let reopened = SourceRegistry::open(root.path()).unwrap();
        assert_eq!(nodes, reopened.repository_catalog_nodes().unwrap());
        let static_sources = reopened
            .repository_static_sources(&reopened.overlay.sources[0])
            .unwrap();
        assert_eq!(static_sources[1].id, "local:fixture");
        assert_eq!(static_sources[1].members[1].password, "secret-one");
        assert!(static_sources[1].members[1]
            .categories
            .contains(&"分类覆盖".to_owned()));
    }

    #[test]
    fn subscription_reuses_container_and_generation_conflict_preserves_it() {
        let root = tempdir().unwrap();
        let root_text = root.path().to_str().unwrap();
        let metadata = seed(root_text);
        register_market_repository(root_text, 0, URL, &metadata).unwrap();
        assert_eq!(
            register_market_repository(root_text, 0, URL, &metadata)
                .unwrap_err()
                .code,
            "generation_conflict"
        );
        let updated = register_market_repository(root_text, 1, URL, &metadata).unwrap();
        assert_eq!(updated["added"], false);
        assert_eq!(
            SourceRegistry::open(root.path())
                .unwrap()
                .overlay
                .sources
                .len(),
            1
        );
    }
}
