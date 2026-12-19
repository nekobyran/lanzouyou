use std::collections::{HashSet, VecDeque};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use crate::error::{CoreError, CoreResult};

use super::super::{
    catalog::{
        CatalogItemRef, CatalogNode, CatalogNodeKind, CatalogPage, CatalogPageRequest,
        CatalogSearchPlan, CatalogSummary, CatalogTarget,
    },
    handle_registry,
    model::{LibraryFolder, LibraryItem, LibrarySource, LibrarySourceKind, SourceKind},
};
use super::{categories_match, normalize_categories, SourceRegistry, StoredMember, StoredSource};

const DEFAULT_PAGE_LIMIT: usize = 100;
const MAX_PAGE_LIMIT: usize = 200;

impl SourceRegistry {
    pub(crate) fn merged_catalog_summary(&self) -> CoreResult<CatalogSummary> {
        let nodes = self.all_catalog_nodes()?;
        Ok(CatalogSummary {
            revision: self.catalog_revision(),
            official_count: nodes
                .iter()
                .filter(|node| {
                    node.parent_id.is_empty() && node.kind == CatalogNodeKind::RemoteSource
                })
                .count(),
            composite_count: nodes
                .iter()
                .filter(|node| node.parent_id.is_empty() && node.kind == CatalogNodeKind::Composite)
                .count(),
            node_count: nodes.len(),
            searchable_count: nodes.iter().filter(|node| node.searchable).count(),
        })
    }

    pub(crate) fn merged_catalog_page(
        &self,
        request: CatalogPageRequest,
    ) -> CoreResult<CatalogPage> {
        let limit = match request.limit {
            0 => DEFAULT_PAGE_LIMIT,
            value if value <= MAX_PAGE_LIMIT => value,
            _ => return Err(CoreError::invalid("catalog page limit 不能超过 200")),
        };
        let parent = request.parent_id.trim();
        if parent.chars().count() > 4096 || parent.chars().any(char::is_control) {
            return Err(CoreError::invalid("catalog parentId 格式无效"));
        }
        let query = request.query.trim().to_lowercase();
        if query.chars().count() > 256 || query.chars().any(char::is_control) {
            return Err(CoreError::invalid("catalog query 格式无效"));
        }
        let labels = normalize_categories(request.category_ids.iter());
        let all = self.all_catalog_nodes()?;
        if !parent.is_empty() && !all.iter().any(|node| node.id == parent) {
            return Err(CoreError::invalid("catalog parentId 不存在"));
        }
        let custom = self
            .overlay
            .categories
            .iter()
            .find(|category| category.id == request.category_id);
        let kind = if custom.is_some() {
            None
        } else {
            super::super::catalog::parse_category(&request.category_id)?
        };
        let selected = if parent.is_empty() {
            None
        } else {
            Some(super::source_search::selected_nodes(
                &all,
                &[parent.to_owned()],
            )?)
        };
        let recursive = !query.is_empty() || !labels.is_empty();
        let mut nodes = all
            .into_iter()
            .filter(|node| {
                let in_path = if recursive {
                    node.id != parent && selected.as_ref().is_none_or(|ids| ids.contains(&node.id))
                } else {
                    node.parent_id == parent
                };
                in_path
                    && kind.is_none_or(|kind| node.kind == kind)
                    && (labels.is_empty() || node.kind != CatalogNodeKind::Folder)
                    && categories_match(&node.categories, &labels)
                    && (query.is_empty() || fold_node(node).contains(&query))
                    && custom.is_none_or(|category| {
                        category
                            .source_ids
                            .iter()
                            .any(|id| id == &node.id || id == &node.source_id)
                    })
            })
            .collect::<Vec<_>>();
        nodes.sort_by(|left, right| {
            left.title
                .cmp(&right.title)
                .then_with(|| left.id.cmp(&right.id))
        });
        nodes.dedup_by(|left, right| left.id == right.id);
        let scope = catalog_cursor_scope(
            self.overlay.generation,
            parent,
            &request.category_id,
            &labels,
            &query,
        );
        let offset = if request.cursor.is_empty() {
            0
        } else {
            decode_catalog_cursor(&request.cursor, &scope)?
        };
        if offset > nodes.len() {
            return Err(CoreError::invalid("catalog cursor 已失效"));
        }
        let end = offset.saturating_add(limit).min(nodes.len());
        let mut page_nodes = nodes[offset..end].to_vec();
        for node in &mut page_nodes {
            node.catalog_identity = self.catalog_node_identity(node)?;
        }
        Ok(CatalogPage {
            revision: self.catalog_revision(),
            total: nodes.len(),
            next_cursor: if end < nodes.len() {
                encode_catalog_cursor(end, &scope)
            } else {
                String::new()
            },
            has_more: end < nodes.len(),
            nodes: page_nodes,
        })
    }

    pub(crate) fn all_catalog_nodes(&self) -> CoreResult<Vec<CatalogNode>> {
        let mut nodes = self.visible_baseline_tree()?;
        nodes.extend(self.overlay_nodes_recursive());
        nodes.extend(self.repository_catalog_nodes()?);
        for node in &mut nodes {
            node.categories = self.node_labels(node);
        }
        Ok(nodes)
    }

    pub(crate) fn catalog_node_identity(&self, node: &CatalogNode) -> CoreResult<String> {
        match node.kind {
            CatalogNodeKind::Folder
            | CatalogNodeKind::Composite
            | CatalogNodeKind::Repository
            | CatalogNodeKind::Web => Ok(serde_json::json!(["node", node.id]).to_string()),
            _ => {
                let target = self.merged_catalog_target(&node.id, None)?;
                Ok(super::super::catalog_actions::catalog_target_identity(
                    &target,
                ))
            }
        }
    }

    pub(crate) fn merged_search_plan_for_kind(
        &self,
        query: &str,
        scope_ids: &[String],
        category_ids: &[String],
        level: u8,
        source_kind: SourceKind,
    ) -> CoreResult<CatalogSearchPlan> {
        // Keep the caller's text intact: `SearchQuery` owns the Java
        // `String.trim` / Locale.ROOT folding contract, and the source-local
        // API needs the original needle.
        let trimmed = super::super::matching::java_trim(query);
        if trimmed.chars().count() > 100
            || trimmed
                .chars()
                .any(super::super::matching::invalid_query_control)
            || (trimmed.is_empty() && category_ids.is_empty())
        {
            return Err(CoreError::invalid("catalog search query 格式无效"));
        }
        // `scopeIds` may now mix opaque `item:` handles — a live remote folder
        // resolved through the Rust handle registry — with catalog node ids.
        // Handles never enter the local tree lookup, and an unparseable or
        // non-directory handle fails the request instead of silently widening
        // the search to the whole library or trusting a Dart-supplied URL.
        let (handle_scopes, node_scopes) = split_scope_ids(scope_ids)?;
        if !category_ids.is_empty() {
            for handle in &handle_scopes {
                self.handle_scope_source(handle)?;
            }
            if node_scopes.is_empty() && !handle_scopes.is_empty() {
                return Ok(CatalogSearchPlan {
                    sources: Vec::new(),
                    local_items: Vec::new(),
                    canonical_source_ids: Default::default(),
                });
            }
            let mut plan = self.category_search_plan(query, &node_scopes, category_ids, level)?;
            filter_search_kind(&mut plan, source_kind);
            return Ok(plan);
        }
        let all = self.all_catalog_nodes()?;
        let selected: HashSet<String> = if node_scopes.is_empty() {
            if scope_ids.is_empty() {
                all.iter().map(|node| node.id.clone()).collect()
            } else {
                // Only handle scopes were requested: the local catalog stays
                // unselected so no node source leaks into the result.
                HashSet::new()
            }
        } else {
            super::source_search::selected_nodes(&all, &node_scopes)?
        };
        let baseline_scopes = if scope_ids.is_empty() {
            self.visible_baseline_roots()
                .into_iter()
                .map(|node| node.id)
                .collect::<Vec<_>>()
        } else {
            all.iter()
                .filter(|node| {
                    self.baseline.is_known_node(&node.id)
                        && node_scopes.iter().any(|id| {
                            id == &node.id || id == &node.source_id || id == &node.share_url
                        })
                })
                .map(|node| node.id.clone())
                .collect::<Vec<_>>()
        };
        let mut plan = if baseline_scopes.is_empty() {
            CatalogSearchPlan {
                sources: Vec::new(),
                local_items: Vec::new(),
                canonical_source_ids: Default::default(),
            }
        } else {
            self.baseline.search_plan(query, &baseline_scopes, level)?
        };
        let projected = self.repository_projection(None)?;
        for source in self
            .overlay
            .sources
            .iter()
            .chain(projected.iter().map(|entry| &entry.source))
        {
            if source.kind == 1 {
                let mut scoped = source.clone();
                scoped
                    .members
                    .retain(|member| selected.contains(&overlay_member_id(source, member)));
                self.append_overlay_search(&scoped, query, level, &mut plan)?;
            } else if selected.contains(&source.id) {
                self.append_overlay_search(source, query, level, &mut plan)?;
            }
        }
        for handle in &handle_scopes {
            plan.add_source(self.handle_scope_source(handle)?);
        }
        let mut urls = HashSet::new();
        plan.sources
            .retain(|source| urls.insert(source.share_url.clone()));
        filter_search_kind(&mut plan, source_kind);
        Ok(plan)
    }

    pub(crate) fn merged_catalog_target(
        &self,
        node_id: &str,
        item_ref: Option<&CatalogItemRef>,
    ) -> CoreResult<CatalogTarget> {
        if let Some(item_ref) = item_ref {
            let mut target = self.baseline.target_for_ref(item_ref)?;
            target.password = self
                .resolve_catalog_handle(item_ref.source_id.trim())?
                .password;
            return Ok(target);
        }
        if let Some(target) = self.repository_target(node_id)? {
            return Ok(target);
        }
        if self.is_hidden_baseline(node_id) {
            return Err(CoreError::invalid("catalog nodeId 已隐藏"));
        }
        for source in &self.overlay.sources {
            if source.id == node_id {
                if source.kind == 1 || source.kind == 4 {
                    return Err(CoreError::invalid("catalog 本地容器不是远程目标"));
                }
                if source.kind == 3 {
                    return Err(CoreError::new(
                        "web_source_requires_browser",
                        "网页源请使用 Web 页面打开",
                        false,
                    ));
                }
                return Ok(CatalogTarget {
                    source_id: source.id.clone(),
                    title: source.title.clone(),
                    url: source.url.clone(),
                    share_url: source.url.clone(),
                    is_folder: source.kind == 0,
                    single_software: source.kind == 2,
                    password: source.password.clone(),
                });
            }
            if let Some(member) = source
                .members
                .iter()
                .find(|member| overlay_member_id(source, member) == node_id)
            {
                if member.kind == 3 {
                    return Err(CoreError::invalid("catalog 本地文件夹不是远程目标"));
                }
                return Ok(member_target(source, member));
            }
        }
        self.baseline.target(node_id)
    }

    fn resolve_catalog_handle(&self, handle: &str) -> CoreResult<CatalogTarget> {
        let (mut target, parent) = handle_registry::resolve_scoped(handle)?;
        if let Some(parent) = parent {
            if parent.domain != handle_registry::ScopeDomain::Catalog
                || std::fs::canonicalize(&parent.storage_root).map_err(CoreError::io)? != self.root
            {
                return Err(CoreError::invalid("目录引用不属于当前来源工作区"));
            }
            let current = self.merged_catalog_target(&parent.parent_id, None)?;
            let current_url = if current.share_url.is_empty() {
                &current.url
            } else {
                &current.share_url
            };
            if current_url != &parent.parent_url {
                return Err(CoreError::invalid("目录引用的父来源已改变"));
            }
            target.password = current.password;
        }
        Ok(target)
    }

    fn handle_scope_source(&self, handle: &str) -> CoreResult<LibrarySource> {
        let target = self.resolve_catalog_handle(handle)?;
        if !target.is_folder {
            return Err(CoreError::invalid("catalog scopeId 必须是远程文件夹引用"));
        }
        let share_url = if target.share_url.is_empty() {
            target.url.clone()
        } else {
            target.share_url.clone()
        };
        if share_url.is_empty() {
            return Err(CoreError::invalid("catalog scopeId 缺少分享地址"));
        }
        Ok(LibrarySource {
            source_id: target.source_id,
            title: target.title,
            share_url,
            password: target.password,
        })
    }

    pub(crate) fn merged_local_source_folder(
        &self,
        node_id: &str,
        page: u32,
    ) -> CoreResult<Option<LibraryFolder>> {
        if let Some(folder) = self.repository_local_folder(node_id, page)? {
            return Ok(Some(folder));
        }
        if self.repository_target(node_id)?.is_some() {
            return Ok(None);
        }
        if let Some(source) = self
            .overlay
            .sources
            .iter()
            .find(|source| source.id == node_id)
        {
            if source.kind != 1 {
                return Ok(None);
            }
            if page == 0 || page > 1_000 {
                return Err(CoreError::invalid("catalog browse page 必须为 1-1000"));
            }
            let files = source
                .members
                .iter()
                .filter(|member| member.kind != 3)
                .collect::<Vec<_>>();
            let start = (page as usize - 1).saturating_mul(50);
            let end = start.saturating_add(50).min(files.len());
            let mut items = Vec::new();
            if start < files.len() {
                for member in &files[start..end] {
                    let target = member_target(source, member);
                    let handle = handle_registry::register(target)?;
                    items.push(member_item(source, member, handle));
                }
            }
            return Ok(Some(LibraryFolder {
                source_id: source.id.clone(),
                kind: LibrarySourceKind::Directory,
                title: source.title.clone(),
                publisher: source.publisher.clone(),
                avatar_url: source.avatar.clone(),
                description: source.description.clone(),
                save_url: String::new(),
                url: String::new(),
                folder_id: source.id.clone(),
                page,
                has_more: end < files.len(),
                next_page_ready_at_ms: 0,
                remote_search: false,
                items,
                api_folder_count: 0,
            }));
        }
        if self.is_hidden_baseline(node_id) {
            return Err(CoreError::invalid("catalog nodeId 已隐藏"));
        }
        self.baseline.local_source_folder(node_id, page)
    }

    fn append_overlay_search(
        &self,
        source: &StoredSource,
        query: &str,
        level: u8,
        plan: &mut CatalogSearchPlan,
    ) -> CoreResult<()> {
        let prepared = super::super::matching::SearchQuery::new(query);
        // A single character keeps the same contract as the baseline catalog:
        // it only looks at the title, never publisher/description.
        let name_only = prepared.folded.chars().count() == 1;
        if source.kind == 0 && source.searchable {
            plan.add_source(LibrarySource {
                source_id: source.id.clone(),
                title: source.title.clone(),
                share_url: source.url.clone(),
                password: source.password.clone(),
            });
            return Ok(());
        }
        let source_text = if name_only {
            source.title.clone()
        } else {
            fold_source(source)
        };
        if matches!(source.kind, 2 | 3)
            && super::super::search::name_matches(&source_text, &prepared, level)
        {
            let handle = handle_registry::register(CatalogTarget {
                source_id: source.id.clone(),
                title: source.title.clone(),
                url: source.url.clone(),
                share_url: source.url.clone(),
                is_folder: false,
                single_software: true,
                password: source.password.clone(),
            })?;
            let mut item = source_item(source, handle);
            item.catalog_identity = self.catalog_node_identity(&source_node(source))?;
            plan.local_items.push(item);
        }
        if source.kind == 1 {
            for member in &source.members {
                if member.kind == 3 {
                    continue;
                }
                if matches!(member.kind, 2 | 4) && member.searchable {
                    plan.add_source(LibrarySource {
                        source_id: overlay_member_id(source, member),
                        title: member.title.clone(),
                        share_url: member.url.clone(),
                        password: member.password.clone(),
                    });
                } else {
                    let member_text = if name_only {
                        member.title.clone()
                    } else {
                        fold_member(member)
                    };
                    if !super::super::search::name_matches(&member_text, &prepared, level) {
                        continue;
                    }
                    let handle = handle_registry::register(member_target(source, member))?;
                    plan.local_items.push(member_item(source, member, handle));
                }
            }
        }
        Ok(())
    }

    fn collect_baseline_page(
        &self,
        parent_id: &str,
        category_id: &str,
        query: &str,
    ) -> CoreResult<Vec<CatalogNode>> {
        let mut output = Vec::new();
        let mut cursor = String::new();
        loop {
            let page = self.baseline.page(CatalogPageRequest {
                parent_id: parent_id.to_owned(),
                category_id: category_id.to_owned(),
                category_ids: Vec::new(),
                query: query.to_owned(),
                cursor,
                limit: MAX_PAGE_LIMIT,
            })?;
            output.extend(
                page.nodes
                    .into_iter()
                    .filter(|node| !self.is_hidden_baseline_node(node)),
            );
            if !page.has_more {
                break;
            }
            cursor = page.next_cursor;
        }
        Ok(output)
    }

    /// The labels that apply to one catalog node, folding a packaged node's
    /// persisted baseline overlay into the labels carried by the node itself.
    pub(super) fn node_labels(&self, node: &CatalogNode) -> Vec<String> {
        if node.id.starts_with("https://github.com/") && node.id.contains("::source::") {
            if let Some(entry) = self
                .overlay
                .baseline_categories
                .iter()
                .find(|entry| entry.node_id == node.id)
            {
                return super::merge_manual(&node.categories, &entry.categories);
            }
            return node.categories.clone();
        }
        self.baseline_category_labels(node)
    }

    fn visible_baseline_tree(&self) -> CoreResult<Vec<CatalogNode>> {
        let mut output = Vec::new();
        let mut parents = VecDeque::from([String::new()]);
        while let Some(parent) = parents.pop_front() {
            let nodes = self.collect_baseline_page(&parent, "all", "")?;
            for node in nodes {
                if node.has_children {
                    parents.push_back(node.id.clone());
                }
                output.push(node);
            }
        }
        Ok(output)
    }

    fn visible_baseline_roots(&self) -> Vec<CatalogNode> {
        self.baseline
            .registry_baseline_nodes()
            .into_iter()
            .filter(|node| !self.is_hidden_baseline_node(node))
            .collect()
    }

    fn overlay_nodes_recursive(&self) -> Vec<CatalogNode> {
        let mut nodes = Vec::new();
        for source in &self.overlay.sources {
            nodes.push(source_node(source));
            for member in &source.members {
                nodes.push(member_node(source, member));
            }
        }
        nodes
    }

    fn is_hidden_baseline(&self, id: &str) -> bool {
        self.overlay
            .hidden_baseline_ids
            .iter()
            .any(|hidden| hidden == id)
    }

    fn is_hidden_baseline_node(&self, node: &CatalogNode) -> bool {
        self.overlay.hidden_baseline_ids.iter().any(|hidden| {
            hidden == &node.id || hidden == &node.source_id || hidden == &node.share_url
        })
    }

    fn catalog_revision(&self) -> String {
        format!(
            "registry:{}:{}",
            self.baseline.summary().revision,
            self.overlay.generation
        )
    }
}

pub(super) fn source_node(source: &StoredSource) -> CatalogNode {
    CatalogNode {
        catalog_identity: String::new(),
        id: source.id.clone(),
        parent_id: String::new(),
        source_id: source.id.clone(),
        kind: match source.kind {
            1 => CatalogNodeKind::Composite,
            2 => CatalogNodeKind::SingleSoftware,
            3 => CatalogNodeKind::Web,
            4 => CatalogNodeKind::Repository,
            _ => CatalogNodeKind::RemoteSource,
        },
        title: source.title.clone(),
        publisher: source.publisher.clone(),
        description: source.description.clone(),
        // `avatar` is the publisher avatar; `icon` is the repository or
        // software icon. They are separate fields and never stand in for one
        // another.
        avatar_url: source.avatar.clone(),
        icon_url: source.icon.clone(),
        size: String::new(),
        time: String::new(),
        searchable: source.searchable,
        child_directory: source.child_directory,
        origin_path: source.origin_path.clone(),
        origin_url: source.origin_url.clone(),
        // A composite lists its members; a `kind: 4` repository container lists
        // its cached inner sources through the repository client.
        has_children: (source.kind == 1 && !source.members.is_empty()) || source.kind == 4,
        error_code: source_error(source),
        share_url: source.url.clone(),
        categories: source.categories.clone(),
    }
}

pub(super) fn member_node(source: &StoredSource, member: &StoredMember) -> CatalogNode {
    CatalogNode {
        catalog_identity: String::new(),
        id: overlay_member_id(source, member),
        parent_id: if member.parent_id.is_empty() {
            source.id.clone()
        } else {
            format!("{}::{}", source.id, member.parent_id)
        },
        source_id: source.id.clone(),
        kind: match member.kind {
            3 => CatalogNodeKind::Folder,
            2 | 4 => CatalogNodeKind::RemoteSource,
            _ => CatalogNodeKind::File,
        },
        title: member.title.clone(),
        publisher: source.publisher.clone(),
        description: member.description.clone(),
        avatar_url: String::new(),
        icon_url: member.icon_url.clone(),
        size: member.size.clone(),
        time: member.time.clone(),
        searchable: member.searchable,
        child_directory: false,
        origin_path: String::new(),
        origin_url: String::new(),
        has_children: member.kind == 3,
        error_code: (!member.error.is_empty()).then(|| "source_unavailable".to_owned()),
        share_url: member.url.clone(),
        categories: member.categories.clone(),
    }
}

fn source_error(source: &StoredSource) -> Option<String> {
    (!source.error.is_empty()).then(|| "source_unavailable".to_owned())
}

pub(super) fn overlay_member_id(source: &StoredSource, member: &StoredMember) -> String {
    format!("{}::{}", source.id, member.id)
}

/// Splits `scopeIds` into resolved opaque handles and catalog node ids.
///
/// Anything that is not an `item:` handle keeps the existing local-tree path.
fn split_scope_ids(scope_ids: &[String]) -> CoreResult<(Vec<String>, Vec<String>)> {
    if scope_ids.len() > 4_096 {
        return Err(CoreError::invalid("catalog scopeIds 不能超过 4096 个"));
    }
    let mut handles = Vec::new();
    let mut nodes = Vec::new();
    for scope in scope_ids {
        let scope = scope.trim();
        if scope.is_empty() || scope.chars().count() > 4_096 || scope.chars().any(char::is_control)
        {
            return Err(CoreError::invalid("catalog scopeId 格式无效"));
        }
        if scope.starts_with("item:") {
            handles.push(scope.to_owned());
        } else {
            nodes.push(scope.to_owned());
        }
    }
    Ok((handles, nodes))
}

fn filter_search_kind(plan: &mut CatalogSearchPlan, kind: SourceKind) {
    if kind == SourceKind::All {
        return;
    }
    if kind == SourceKind::Website {
        plan.sources.clear();
    }
    plan.local_items.retain(|item| {
        let website = item.catalog_kind == Some(CatalogNodeKind::Web);
        website == (kind == SourceKind::Website)
    });
}

pub(super) fn member_target(source: &StoredSource, member: &StoredMember) -> CatalogTarget {
    CatalogTarget {
        source_id: overlay_member_id(source, member),
        title: member.title.clone(),
        url: member.url.clone(),
        share_url: member.url.clone(),
        is_folder: matches!(member.kind, 2 | 4),
        single_software: false,
        password: member.password.clone(),
    }
}

fn member_item(source: &StoredSource, member: &StoredMember, handle: String) -> LibraryItem {
    LibraryItem {
        catalog_node_id: overlay_member_id(source, member),
        catalog_kind: Some(member_node(source, member).kind),
        catalog_identity: super::super::catalog_actions::catalog_target_identity(&member_target(
            source, member,
        )),
        source_id: handle,
        title: member.title.clone(),
        url: member.url.clone(),
        share_url: member.url.clone(),
        size: member.size.clone(),
        time: member.time.clone(),
        icon_url: member.icon_url.clone(),
        source: source.title.clone(),
        description: member.description.clone(),
        folder_id: member.parent_id.clone(),
        is_folder: matches!(member.kind, 2 | 4),
        indexed: false,
        categories: member.categories.clone(),
        ..LibraryItem::default()
    }
}

fn source_item(source: &StoredSource, handle: String) -> LibraryItem {
    LibraryItem {
        catalog_node_id: source.id.clone(),
        catalog_kind: Some(source_node(source).kind),
        source_id: handle,
        title: source.title.clone(),
        url: source.url.clone(),
        share_url: source.url.clone(),
        icon_url: source.icon.clone(),
        source: source.publisher.clone(),
        description: source.description.clone(),
        is_folder: false,
        categories: source.categories.clone(),
        ..LibraryItem::default()
    }
}

fn fold_node(node: &CatalogNode) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        node.title, node.publisher, node.description, node.origin_path
    )
    .to_lowercase()
}
fn fold_source(source: &StoredSource) -> String {
    format!(
        "{}\n{}\n{}",
        source.title, source.publisher, source.description
    )
    .to_lowercase()
}
fn fold_member(member: &StoredMember) -> String {
    format!("{}\n{}", member.title, member.description).to_lowercase()
}

fn catalog_cursor_scope(
    generation: u64,
    parent: &str,
    category: &str,
    labels: &[String],
    query: &str,
) -> String {
    format!(
        "{generation}\0{parent}\0{category}\0{}\0{query}",
        serde_json::json!(labels)
    )
}
fn encode_catalog_cursor(offset: usize, scope: &str) -> String {
    let mut bytes = Vec::with_capacity(8 + scope.len());
    bytes.extend_from_slice(&(offset as u64).to_be_bytes());
    bytes.extend_from_slice(scope.as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}
fn decode_catalog_cursor(value: &str, scope: &str) -> CoreResult<usize> {
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| CoreError::invalid("catalog cursor 无效"))?;
    if bytes.len() < 8 || bytes[8..] != *scope.as_bytes() {
        return Err(CoreError::invalid("catalog cursor 已失效"));
    }
    usize::try_from(u64::from_be_bytes(bytes[..8].try_into().expect("cursor")))
        .map_err(|_| CoreError::invalid("catalog cursor 超出范围"))
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::library::handle_registry;
    use crate::library::source_registry::SourceDraft;

    fn overlay_source_draft(title: &str, url: &str) -> SourceDraft {
        SourceDraft {
            title: title.to_owned(),
            url: url.to_owned(),
            password: String::new(),
            searchable: true,
            category_id: String::new(),
        }
    }

    fn register_folder_handle(url: &str, password: &str, is_folder: bool) -> String {
        handle_registry::register(handle_registry::HandleTarget {
            source_id: "remote-folder".to_owned(),
            title: "受保护目录".to_owned(),
            url: url.to_owned(),
            share_url: url.to_owned(),
            is_folder,
            single_software: false,
            password: password.to_owned(),
        })
        .unwrap()
    }

    #[test]
    fn category_scope_handles_do_not_expand_local_path_union() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:scope-categories","kind":1,"title":"Collection","members":[{"id":"selected","kind":3,"title":"Selected"},{"id":"one","parent":"selected","kind":1,"title":"Needle one","url":"https://www.lanzoux.com/ione"},{"id":"two","parent":"selected","kind":1,"title":"Needle two","url":"https://www.lanzoux.com/itwo"},{"id":"outside","kind":1,"title":"Needle outside","url":"https://www.lanzoux.com/ioutside"}]}]}"#).unwrap();
        registry
            .set_node_categories(1, "local:scope-categories::one", vec!["工具".into()])
            .unwrap();
        registry
            .set_node_categories(2, "local:scope-categories::two", vec!["媒体".into()])
            .unwrap();
        registry
            .set_node_categories(3, "local:scope-categories::outside", vec!["工具".into()])
            .unwrap();
        let handle = register_folder_handle("https://www.lanzoux.com/remote-child", "", true);
        let labels = vec!["工具".into(), "媒体".into()];

        let only_handle = registry
            .merged_search_plan_for_kind(
                "needle",
                std::slice::from_ref(&handle),
                &labels,
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert!(only_handle.sources.is_empty());
        assert!(only_handle.local_items.is_empty());

        let mixed = registry
            .merged_search_plan_for_kind(
                "needle",
                &[handle, "local:scope-categories::selected".into()],
                &labels,
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert!(mixed.sources.is_empty());
        let titles: Vec<_> = mixed
            .local_items
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(titles.len(), 2);
        assert!(titles.contains(&"Needle one"));
        assert!(titles.contains(&"Needle two"));
        for item in &mixed.local_items {
            let json = serde_json::to_value(item).unwrap();
            let expected = match item.title.as_str() {
                "Needle one" => "local:scope-categories::one",
                "Needle two" => "local:scope-categories::two",
                _ => unreachable!(),
            };
            assert_eq!(json["catalogNodeId"], expected);
            assert_eq!(json["catalogKind"], "file");
        }
    }

    #[test]
    fn category_scope_rejects_invalid_and_file_handles() {
        let root = tempdir().unwrap();
        let registry = SourceRegistry::open(root.path()).unwrap();
        let forged = format!("item:{}", "A".repeat(32));
        let file = register_folder_handle("https://www.lanzoux.com/file", "", false);
        for handle in [forged, file] {
            assert!(registry
                .merged_search_plan_for_kind(
                    "needle",
                    &[handle],
                    &["工具".into()],
                    0,
                    crate::library::model::SourceKind::All
                )
                .is_err());
        }
    }

    /// An opaque folder handle searched as a scope keeps its access code and
    /// resolves only that one remote directory.
    #[test]
    fn opaque_folder_scope_preserves_password_and_searches_only_that_directory() {
        let root = tempdir().unwrap();
        let registry = SourceRegistry::open(root.path()).unwrap();

        let handle = register_folder_handle(
            "https://www.lanzoux.com/protected-folder",
            "private-code",
            true,
        );
        let plan = registry
            .merged_search_plan_for_kind(
                "工具",
                std::slice::from_ref(&handle),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();

        assert_eq!(plan.sources.len(), 1);
        assert_eq!(
            plan.sources[0].share_url,
            "https://www.lanzoux.com/protected-folder"
        );
        assert_eq!(plan.sources[0].password, "private-code");
        assert!(plan.local_items.is_empty());

        // The opaque handle remains authoritative; search uses a stable
        // operation identity with an explicit mapping back to that source.
        assert_ne!(plan.sources[0].source_id, handle);
        assert_eq!(plan.sources[0].source_id, "remote-folder");
        assert_eq!(
            plan.canonical_source_ids.get(&plan.sources[0].source_id),
            Some(&"remote-folder".to_owned())
        );
        let repeated = registry
            .merged_search_plan_for_kind(
                "工具",
                std::slice::from_ref(&handle),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert_eq!(repeated.sources[0].source_id, plan.sources[0].source_id);
        let resolved = handle_registry::resolve(&handle).unwrap();
        assert_eq!(resolved.password, "private-code");
        assert!(resolved.is_folder);
    }

    /// A forged or expired handle is rejected and never degrades to a whole
    /// library search, and a non-folder handle is refused.
    #[test]
    fn invalid_or_non_folder_scope_handle_fails_instead_of_widening() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry
            .batch_import(
                0,
                vec![overlay_source_draft(
                    "OverlayWholeLibrary",
                    "https://www.lanzoux.com/i-whole-library",
                )],
            )
            .unwrap();

        let forged = format!("item:{}", "A".repeat(32));
        assert!(registry
            .merged_search_plan_for_kind(
                "库",
                std::slice::from_ref(&forged),
                &[],
                0,
                crate::library::model::SourceKind::All
            )
            .is_err());

        let file_handle =
            register_folder_handle("https://www.lanzoux.com/i-single-file", "file-code", false);
        assert!(registry
            .merged_search_plan_for_kind(
                "库",
                std::slice::from_ref(&file_handle),
                &[],
                0,
                crate::library::model::SourceKind::All
            )
            .is_err());
    }

    /// Overlay sources use the same four-level matcher as packaged nodes: the
    /// title/publisher/description corpus is matched at the requested level,
    /// ASCII whitespace splits terms, and a single character is title-only.
    #[test]
    fn overlay_search_plan_uses_the_same_levels_and_single_char_title_rule() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry
            .import_rules_bytes(
                0,
                r#"{"version":2,"sources":[{"v":2,"id":"local:single","kind":2,"title":"Rust Tool","searchable":true,"publisher":"Publisher","description":"工具合集","url":"https://www.lanzoux.com/i-single"}]}"#.as_bytes(),
            )
            .unwrap();

        // The bundled baseline also answers these queries, so assertions look
        // at the imported item rather than the whole merged result size.
        let hits = |query: &str, level: u8| {
            registry
                .merged_search_plan_for_kind(
                    query,
                    &[],
                    &[],
                    level,
                    crate::library::model::SourceKind::All,
                )
                .unwrap()
                .local_items
                .iter()
                .any(|item| item.title == "Rust Tool")
        };
        // Level 0: exact contains and ASCII terms both match; a subsequence does not.
        assert!(hits("tool", 0));
        assert!(hits("tool rust", 0));
        assert!(!hits("rs", 0));
        // Level 1 accepts the short subsequence over the title.
        assert!(hits("rs", 1));
        // Publisher and description still feed the multi-character search.
        assert!(hits("publisher", 0));
        // A single character matches the title only (`具` lives in the description).
        assert!(registry
            .merged_search_plan_for_kind("具", &[], &[], 3, crate::library::model::SourceKind::All)
            .unwrap()
            .local_items
            .iter()
            .all(|item| item.title != "Rust Tool"));
    }

    /// A handle scope unioned with a local node scope adds both ranges without
    /// leaking unrelated sources.
    #[test]
    fn handle_scope_union_with_node_scope_keeps_both_ranges_and_no_others() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry
            .batch_import(
                0,
                vec![
                    overlay_source_draft("OverlayScopedSource", "https://www.lanzoux.com/i-scoped"),
                    overlay_source_draft(
                        "OverlayUnrelatedSource",
                        "https://www.lanzoux.com/i-unrelated",
                    ),
                ],
            )
            .unwrap();
        let snapshot = registry.snapshot();
        let scoped_id = snapshot
            .user_sources
            .iter()
            .find(|source| source.title == "OverlayScopedSource")
            .unwrap()
            .id
            .clone();

        let handle =
            register_folder_handle("https://www.lanzoux.com/handle-folder", "handle-code", true);

        let only_handle = registry
            .merged_search_plan_for_kind(
                "Source",
                std::slice::from_ref(&handle),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert_eq!(only_handle.sources.len(), 1);
        assert_eq!(
            only_handle.sources[0].share_url,
            "https://www.lanzoux.com/handle-folder"
        );

        let union = registry
            .merged_search_plan_for_kind(
                "Source",
                &[handle.clone(), scoped_id],
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        let urls = union
            .sources
            .iter()
            .map(|source| source.share_url.as_str())
            .collect::<Vec<_>>();
        assert_eq!(urls.len(), 2, "both scopes contribute exactly one source");
        assert!(urls.iter().any(|url| url.ends_with("i-scoped")));
        assert!(urls.iter().any(|url| url.ends_with("handle-folder")));
        assert!(
            urls.iter().all(|url| !url.contains("i-unrelated")),
            "an unrelated source must never widen the union"
        );
    }

    #[test]
    fn imported_source_is_visible_in_merged_catalog_and_delete_removes_it() {
        let root = tempdir().unwrap();
        let mut registry = SourceRegistry::open(root.path()).unwrap();
        registry
            .batch_import(
                0,
                vec![SourceDraft {
                    title: "OverlayUniqueCustom2026".to_owned(),
                    url: "https://www.lanzoux.com/custom-visible".to_owned(),
                    password: "code".to_owned(),
                    searchable: true,
                    category_id: String::new(),
                }],
            )
            .unwrap();
        let page = registry
            .merged_catalog_page(CatalogPageRequest {
                query: "OverlayUniqueCustom2026".to_owned(),
                ..CatalogPageRequest::default()
            })
            .unwrap();
        assert_eq!(page.nodes.len(), 1);
        assert_eq!(page.nodes[0].title, "OverlayUniqueCustom2026");
        let plan = registry
            .merged_search_plan_for_kind(
                "Custom",
                &[],
                &[],
                3,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert!(plan
            .sources
            .iter()
            .any(|source| source.title == "OverlayUniqueCustom2026"));
        let id = registry.snapshot().user_sources[0].id.clone();
        registry.delete_sources(1, vec![id]).unwrap();
        let page = registry
            .merged_catalog_page(CatalogPageRequest {
                query: "OverlayUniqueCustom2026".to_owned(),
                ..CatalogPageRequest::default()
            })
            .unwrap();
        assert!(page.nodes.is_empty());
    }
}
