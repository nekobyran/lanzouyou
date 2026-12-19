mod api;
mod asset;
mod background_index;
#[cfg(test)]
mod background_index_tests;
mod browse;
mod catalog;
mod catalog_actions;
pub(crate) mod catalog_collect;
#[cfg(test)]
mod catalog_collect_tests;
#[cfg(test)]
mod catalog_source_share_tests;
mod cloud_content;
mod connectivity;
mod direct_link;
mod document;
mod download;
mod filename;
mod fragment_transfer;
mod handle_registry;
mod html;
mod link_router;
mod matching;
mod model;
mod network_profile;
#[cfg(test)]
mod plus_home_kind_tests;
#[cfg(test)]
mod plus_website_identity_tests;
mod premium_save_bridge;
mod premium_share;
mod rate_limit;
mod repackage_android;
mod repackage_common;
mod repackage_windows;
mod resolve;
#[cfg(test)]
mod scope_provenance_tests;
mod search;
mod search_index;
mod security;
mod session;
pub(crate) use session::library_runtime;
mod source_registry;
mod source_selection_export;
mod static_index;
#[cfg(test)]
mod source_selection_export_tests;
mod transfer;
mod url;
mod web_navigation;
mod workspace;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use serde_json::{json, to_value, Value};

use crate::{
    error::{CoreError, CoreResult},
    model::Command,
    operation::OperationHandle,
};

pub(crate) use asset::{fetch_asset, AssetPurpose};
pub(crate) use background_index::BackgroundIndexPath;
pub(crate) use catalog::{CatalogItemRef, CatalogPageRequest};
pub(crate) use catalog_actions::CatalogCollectionAction;
pub(crate) use link_router::LinkPreference;
pub(crate) use model::{BrowseRequest, LibraryItem, LibrarySearchOptions, LibrarySource};
pub(crate) use premium_save_bridge::ordinary_save_entry;
pub(crate) use premium_share::{
    is_premium_share, set_authorization as set_premium_authorization, PremiumAuthorization,
};
pub(crate) use repackage_android::AndroidRepackageRequest;
pub(crate) use repackage_windows::WindowsRepackageRequest;
pub(crate) use source_registry::validate_catalog_seed_file;
pub(crate) use source_registry::ManualSeedSource;
pub(crate) use source_registry::RepositoryExportMode;
pub(crate) use source_registry::{atomic_write, validate_absolute_path};
pub(crate) use source_registry::{register_market_repository, validate_market_source_bytes};
pub(crate) use source_registry::{CategoryDraft, CompositeDraft, SourceDraft, SourceUpdateDraft};
pub(crate) use workspace::WorkspaceRequest;

use model::{
    LibraryCollectResult, LibraryDescription, LibraryDownloadResult, LibraryFolder,
    LibraryProbeResult, LibraryResolved, LibrarySearchResult,
};
use rate_limit::RateLimiter;
use session::LibraryTransport;
use url::SecurityPolicy;

fn bind_workspace_folder_items(
    folder: &mut LibraryFolder,
    source: &LibrarySource,
    parent: &handle_registry::ScopeParent,
) -> CoreResult<()> {
    for item in &mut folder.items {
        if !item.is_folder {
            continue;
        }
        let share_url = if item.share_url.is_empty() {
            item.url.clone()
        } else {
            item.share_url.clone()
        };
        let target = handle_registry::HandleTarget {
            source_id: source.source_id.clone(),
            title: item.title.clone(),
            url: item.url.clone(),
            share_url,
            is_folder: true,
            single_software: false,
            password: source.password.clone(),
        };
        item.scope_ref = handle_registry::register_scoped(target, parent.clone())?;
    }
    Ok(())
}

pub(crate) fn pause_transfer_if_present(operation_id: &str) -> CoreResult<()> {
    match transfer::process_transfers().pause(operation_id) {
        Ok(_) => Ok(()),
        Err(error) if error.code == "transfer_not_found" => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn resume_transfer_if_present(operation_id: &str) -> CoreResult<()> {
    match transfer::process_transfers().resume(operation_id) {
        Ok(_) => Ok(()),
        Err(error) if error.code == "transfer_not_found" => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn cancel_transfer_if_present(operation_id: &str) -> CoreResult<()> {
    background_index::cancel_if_present(operation_id)?;
    match transfer::process_transfers().cancel(operation_id) {
        Ok(_) => Ok(()),
        Err(error) if error.code == "transfer_not_found" => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn import_verification_cookie(url: &str, cookie: &str) -> CoreResult<usize> {
    session::import_user_verification_cookie(url, cookie)
}

pub(crate) fn forget_transfer_if_present(operation_id: &str) -> CoreResult<()> {
    match transfer::process_transfers().forget(operation_id) {
        Ok(()) => Ok(()),
        Err(error) if error.code == "transfer_not_found" => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) struct LibraryService {
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    exchange_delays: resolve::DirectExchangeDelays,
}

fn catalog_canonical_source_id<'a>(
    identities: &'a HashMap<String, String>,
    operation_id: &str,
) -> CoreResult<&'a str> {
    identities
        .get(operation_id)
        .map(String::as_str)
        .ok_or_else(|| CoreError::parse("目录搜索结果缺少来源身份"))
}

impl LibraryService {
    pub(crate) fn new() -> Self {
        Self {
            policy: SecurityPolicy::Production,
            limiter: Arc::new(RateLimiter::production()),
            exchange_delays: resolve::DirectExchangeDelays::production(),
        }
    }

    fn probe(&self, source: LibrarySource) -> CoreResult<LibraryProbeResult> {
        browse::probe(source, self.policy.clone(), self.limiter.clone())
    }

    fn browse(&self, request: BrowseRequest) -> CoreResult<LibraryFolder> {
        let _ = request.refresh;
        browse::browse(
            LibrarySource {
                source_id: request.source_id,
                title: String::new(),
                share_url: request.share_url,
                password: request.password,
            },
            request.page,
            self.policy.clone(),
            self.limiter.clone(),
        )
    }

    fn metadata(
        &self,
        source_id: String,
        share_url: String,
        password: String,
    ) -> CoreResult<LibraryFolder> {
        browse::metadata(
            LibrarySource {
                source_id,
                title: String::new(),
                share_url,
                password,
            },
            self.policy.clone(),
            self.limiter.clone(),
        )
    }

    fn search(
        &self,
        query: String,
        sources: Vec<LibrarySource>,
        options: LibrarySearchOptions,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<LibrarySearchResult> {
        search::search(
            query,
            sources,
            options,
            self.policy.clone(),
            self.limiter.clone(),
            operation.cloned(),
        )
    }

    fn collect(
        &self,
        items: Vec<LibraryItem>,
        sources: Vec<LibrarySource>,
    ) -> CoreResult<LibraryCollectResult> {
        browse::collect(items, sources, self.policy.clone(), self.limiter.clone())
    }

    fn resolve(
        &self,
        source_id: String,
        share_url: String,
        password: String,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<LibraryResolved> {
        resolve::resolve(
            &source_id,
            &share_url,
            &password,
            self.policy.clone(),
            self.exchange_delays,
            operation,
        )
    }

    fn download(
        &self,
        source_id: String,
        share_url: String,
        password: String,
        destination_directory: String,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<LibraryDownloadResult> {
        download::download(
            &source_id,
            &share_url,
            &password,
            &destination_directory,
            self.policy.clone(),
            self.exchange_delays,
            operation,
        )
    }

    fn describe(
        &self,
        source_id: String,
        share_url: String,
        password: String,
    ) -> CoreResult<LibraryDescription> {
        let source = LibrarySource {
            source_id,
            title: String::new(),
            share_url: share_url.clone(),
            password: password.clone(),
        };
        browse::validate_source(&source)?;
        if premium_share::is_premium_share(&share_url) {
            let folder = browse::metadata(source, self.policy.clone(), self.limiter.clone())?;
            return Ok(LibraryDescription {
                description: folder.description,
            });
        }
        let result = (|| {
            let transport = LibraryTransport::build(self.policy.clone())?;
            let page = transport.get_guarded(&share_url, "")?;
            let base_url = reqwest::Url::parse(&page.url)
                .map_err(|_| CoreError::parse("分享页面 URL 无效"))?;
            let folder = html::parse_page(&page.html, &base_url);
            let is_folder = !folder.listing_endpoint.is_empty()
                || (folder.template != html::PageTemplate::Unknown
                    && html::parse_single_file_page(&page.html, &base_url).is_none());
            let description = if is_folder {
                folder.description
            } else {
                html::parse_file_description(&page.html, &base_url)
            }
            .replace('\r', "");
            if description.chars().count() > 8_192 || description.contains('\0') {
                return Err(CoreError::remote("文件简介内容过大或格式无效", false));
            }
            Ok(LibraryDescription { description })
        })();
        result.map_err(|error| security::sanitize_access_code_error(error, !password.is_empty()))
    }

    fn catalog_target(
        &self,
        storage_root: &str,
        node_id: String,
        item_ref: Option<CatalogItemRef>,
    ) -> CoreResult<catalog::CatalogTarget> {
        let has_node = !node_id.trim().is_empty();
        if has_node == item_ref.is_some() {
            return Err(CoreError::invalid(
                "catalog 请求必须且只能提供 nodeId 或 itemRef",
            ));
        }
        source_registry::with_registry(storage_root, |registry| {
            registry.merged_catalog_target(node_id.trim(), item_ref.as_ref())
        })
    }

    fn register_remote_item(
        &self,
        item: &mut LibraryItem,
        password: &str,
        canonical_source_id: &str,
    ) -> CoreResult<()> {
        self.register_remote_item_scoped(item, password, canonical_source_id, None)
    }

    fn register_remote_item_scoped(
        &self,
        item: &mut LibraryItem,
        password: &str,
        canonical_source_id: &str,
        parent: Option<&handle_registry::ScopeParent>,
    ) -> CoreResult<()> {
        let navigation_url = if item.share_url.is_empty() {
            item.url.clone()
        } else {
            item.share_url.clone()
        };
        if navigation_url.is_empty() {
            return Err(CoreError::parse("公共软件库项目缺少服务端分享地址"));
        }
        let target = handle_registry::HandleTarget {
            source_id: canonical_source_id.to_owned(),
            title: item.title.clone(),
            url: if item.url.is_empty() {
                navigation_url.clone()
            } else {
                item.url.clone()
            },
            share_url: navigation_url,
            is_folder: item.is_folder,
            single_software: false,
            password: password.to_owned(),
        };
        Self::mark_target_item(item, &target);
        let handle = match parent {
            Some(parent) if target.is_folder => {
                handle_registry::register_scoped(target, parent.clone())?
            }
            _ => handle_registry::register(target)?,
        };
        item.source_id = handle;
        Ok(())
    }

    fn register_catalog_item(&self, item: &mut LibraryItem) -> CoreResult<()> {
        let target = catalog::builtin_catalog()?.target(&item.source_id)?;
        Self::mark_target_item(item, &target);
        let handle = handle_registry::register(target)?;
        item.source_id = handle;
        Ok(())
    }

    fn mark_target_item(item: &mut LibraryItem, target: &catalog::CatalogTarget) {
        item.catalog_node_id.clear();
        item.catalog_kind = Some(catalog_actions::catalog_target_kind(target));
        item.catalog_identity = catalog_actions::catalog_target_identity(target);
    }

    fn catalog_browse(
        &self,
        storage_root: &str,
        node_id: String,
        item_ref: Option<CatalogItemRef>,
        page: u32,
        refresh: bool,
    ) -> CoreResult<LibraryFolder> {
        if item_ref.is_none() && !node_id.trim().is_empty() {
            let local = source_registry::with_registry(storage_root, |registry| {
                registry.merged_local_source_folder(node_id.trim(), page)
            })?;
            if let Some(mut folder) = local {
                for item in &mut folder.items {
                    if handle_registry::resolve(&item.source_id).is_err()
                        && item.folder_id.is_empty()
                    {
                        self.register_catalog_item(item)?;
                    }
                }
                return Ok(folder);
            }
        }
        let is_node_browse = item_ref.is_none();
        let target = self.catalog_target(storage_root, node_id.clone(), item_ref.clone())?;
        let parent = if let Some(reference) = &item_ref {
            handle_registry::resolve_scoped(reference.source_id.trim())?.1
        } else {
            None
        };
        let binding = if let Some(binding) = parent {
            Some(binding)
        } else if is_node_browse && !node_id.is_empty() {
            Some(handle_registry::ScopeParent {
                domain: handle_registry::ScopeDomain::Catalog,
                storage_root: storage_root.to_owned(),
                parent_id: node_id,
                parent_url: if target.share_url.is_empty() {
                    target.url.clone()
                } else {
                    target.share_url.clone()
                },
            })
        } else {
            None
        };
        if !target.is_folder {
            return Err(CoreError::invalid("catalog browse 目标不是文件夹"));
        }
        let _ = refresh;
        let password = target.password.clone();
        let canonical_source_id = target.source_id.clone();
        let mut folder = browse::browse(
            LibrarySource {
                source_id: catalog::trusted_operation_source_id(&target.source_id),
                title: target.title,
                share_url: target.url,
                password: target.password,
            },
            page,
            self.policy.clone(),
            self.limiter.clone(),
        )?;
        for item in &mut folder.items {
            self.register_remote_item_scoped(
                item,
                &password,
                &canonical_source_id,
                binding.as_ref(),
            )?;
        }
        Ok(folder)
    }

    fn catalog_metadata(
        &self,
        storage_root: &str,
        node_id: String,
        item_ref: Option<CatalogItemRef>,
    ) -> CoreResult<LibraryFolder> {
        if item_ref.is_none() && !node_id.trim().is_empty() {
            let local = source_registry::with_registry(storage_root, |registry| {
                registry.merged_local_source_folder(node_id.trim(), 1)
            })?;
            if let Some(mut folder) = local {
                folder.items.clear();
                folder.has_more = false;
                folder.next_page_ready_at_ms = 0;
                return Ok(folder);
            }
        }
        let target = self.catalog_target(storage_root, node_id, item_ref)?;
        if !target.is_folder {
            return Err(CoreError::invalid("catalog metadata 目标不是文件夹"));
        }
        browse::metadata(
            LibrarySource {
                source_id: catalog::trusted_operation_source_id(&target.source_id),
                title: target.title,
                share_url: target.url,
                password: target.password,
            },
            self.policy.clone(),
            self.limiter.clone(),
        )
    }

    fn route_text_link(
        &self,
        text: &str,
        token_index: usize,
        preference: link_router::LinkPreference,
    ) -> CoreResult<link_router::LinkRoute> {
        let tokens = link_router::tokenize_links(text)?;
        let token = tokens
            .get(token_index)
            .ok_or_else(|| CoreError::invalid("链接 tokenIndex 超出范围"))?;
        let mut route = link_router::route_link(token, preference);
        if token.kind == link_router::LinkKind::LanzouShare
            && matches!(
                route.action,
                link_router::LinkAction::Ask | link_router::LinkAction::Parse
            )
        {
            let canonical = token
                .canonical_url
                .clone()
                .ok_or_else(|| CoreError::invalid("可信蓝奏链接缺少规范地址"))?;
            route.route_handle = Some(handle_registry::register(handle_registry::HandleTarget {
                source_id: "routed-link".to_owned(),
                title: "蓝奏链接".to_owned(),
                url: canonical.clone(),
                share_url: canonical,
                is_folder: true,
                single_software: false,
                password: String::new(),
            })?);
            route.target_url = None;
        }
        Ok(route)
    }

    fn catalog_browse_link(
        &self,
        storage_root: &str,
        route_handle: String,
        page: u32,
        refresh: bool,
    ) -> CoreResult<LibraryFolder> {
        self.catalog_browse(
            storage_root,
            String::new(),
            Some(CatalogItemRef {
                source_id: route_handle,
                title: String::new(),
                url: String::new(),
                share_url: String::new(),
                folder_id: String::new(),
                is_folder: true,
            }),
            page,
            refresh,
        )
    }

    /// Confirm a collection action's target through the canonical resolver so
    /// favorites/recents/downloads share one authority with browse and metadata.
    fn catalog_collection(
        &self,
        storage_root: &str,
        action: CatalogCollectionAction,
    ) -> CoreResult<Value> {
        if let CatalogCollectionAction::ShortcutSet {
            node_id, item_ref, ..
        } = &action
        {
            let has_node = !node_id.trim().is_empty();
            if has_node == item_ref.is_some() {
                return Err(CoreError::invalid(
                    "快捷项目必须且只能提供 nodeId 或 itemRef",
                ));
            }
            let selected = if has_node {
                let node_id = node_id.trim().to_owned();
                let node = source_registry::with_registry(storage_root, |registry| {
                    registry
                        .all_catalog_nodes()?
                        .into_iter()
                        .find(|node| node.id == node_id)
                        .ok_or_else(|| CoreError::invalid("快捷项目节点不存在"))
                })?;
                catalog_actions::ConfirmedShortcut::Node(Box::new(node))
            } else {
                catalog_actions::ConfirmedShortcut::Item(self.catalog_target(
                    storage_root,
                    String::new(),
                    item_ref.clone(),
                )?)
            };
            return catalog_actions::execute_shortcut(storage_root, action, Some(selected));
        }
        if matches!(
            action,
            CatalogCollectionAction::ShortcutRemove { .. }
                | CatalogCollectionAction::ShortcutResolve { .. }
        ) {
            return catalog_actions::execute_shortcut(storage_root, action, None);
        }
        // `PremiumTarget` needs a network metadata walk for an ordinary share,
        // so it is resolved here, outside the collection write lock, and never
        // routed through the store path.
        if matches!(action, CatalogCollectionAction::PremiumTarget { .. }) {
            let confirmed = action
                .target_ref()
                .map(|(node_id, item_ref)| {
                    self.catalog_target(storage_root, node_id.to_owned(), item_ref.cloned())
                })
                .transpose()?;
            return catalog_actions::premium_target(confirmed);
        }
        let confirmed = match action.target_ref() {
            Some((node_id, item_ref)) => {
                Some(self.catalog_target(storage_root, node_id.to_owned(), item_ref.cloned())?)
            }
            None => None,
        };
        catalog_actions::execute(storage_root, action, confirmed)
    }

    fn catalog_search_start(
        &self,
        storage_root: &str,
        operation_id: String,
        query: String,
        scope_ids: Vec<String>,
        category_ids: Vec<String>,
        mut options: LibrarySearchOptions,
    ) -> CoreResult<search::IncrementalSearchStart> {
        // The catalog commands already receive the profile storage root; reuse
        // it as the default index root unless the caller set an explicit one.
        if options.index_storage_root.trim().is_empty() {
            options.index_storage_root = storage_root.to_owned();
        }
        let plan = source_registry::with_registry(storage_root, |registry| {
            registry.merged_search_plan_for_kind(
                &query,
                &scope_ids,
                &category_ids,
                options.fuzzy_level,
                options.source_kind,
            )
        })?;
        let source_passwords = Arc::new(
            plan.sources
                .iter()
                .map(|source| (source.source_id.clone(), source.password.clone()))
                .collect::<HashMap<_, _>>(),
        );
        let mapper_passwords = source_passwords.clone();
        let canonical_source_ids = Arc::new(plan.canonical_source_ids.clone());
        let source_only = !category_ids.is_empty();
        let mapper: search::IncrementalItemMapper = Arc::new(move |mut item| {
            if source_only {
                return Ok(item);
            }
            if let Ok(target) = handle_registry::resolve(&item.source_id) {
                Self::mark_target_item(&mut item, &target);
                return Ok(item);
            }
            if let Some(target) = catalog::builtin_catalog()
                .and_then(|catalog| catalog.target(&item.source_id))
                .ok()
                .filter(|target| {
                    !target.is_folder
                        && (target.share_url == item.share_url || target.share_url == item.url)
                })
            {
                Self::mark_target_item(&mut item, &target);
                item.source_id = handle_registry::register(target)?;
                return Ok(item);
            }
            let navigation_url = if item.share_url.is_empty() {
                item.url.clone()
            } else {
                item.share_url.clone()
            };
            if navigation_url.is_empty() {
                return Err(CoreError::parse("增量搜索项目缺少分享地址"));
            }
            let password = mapper_passwords
                .get(&item.source_id)
                .cloned()
                .unwrap_or_default();
            let target = handle_registry::HandleTarget {
                source_id: catalog_canonical_source_id(&canonical_source_ids, &item.source_id)?
                    .to_owned(),
                title: item.title.clone(),
                url: if item.url.is_empty() {
                    navigation_url.clone()
                } else {
                    item.url.clone()
                },
                share_url: navigation_url,
                is_folder: item.is_folder,
                single_software: false,
                password,
            };
            Self::mark_target_item(&mut item, &target);
            item.source_id = handle_registry::register(target)?;
            Ok(item)
        });
        search::start_incremental_search(
            &operation_id,
            query,
            plan.sources,
            options,
            self.policy.clone(),
            self.limiter.clone(),
            plan.local_items,
            Some(mapper),
        )
    }

    fn hydrate_single_software_target(
        &self,
        mut target: catalog::CatalogTarget,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<catalog::CatalogTarget> {
        if !target.single_software {
            return Ok(target);
        }
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let folder = browse::browse(
            LibrarySource {
                source_id: catalog::trusted_operation_source_id(&target.source_id),
                title: target.title.clone(),
                share_url: target.share_url.clone(),
                password: target.password.clone(),
            },
            1,
            self.policy.clone(),
            self.limiter.clone(),
        )?;
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let item = folder
            .items
            .into_iter()
            .find(|item| !item.is_folder)
            .ok_or_else(|| CoreError::parse("单软件源未返回可解析的软件"))?;
        target.title = item.title;
        target.url = item.url;
        target.share_url = if item.share_url.is_empty() {
            target.url.clone()
        } else {
            item.share_url
        };
        target.is_folder = false;
        target.single_software = false;
        Ok(target)
    }

    fn catalog_search(
        &self,
        storage_root: &str,
        query: String,
        scope_ids: Vec<String>,
        category_ids: Vec<String>,
        mut options: LibrarySearchOptions,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<LibrarySearchResult> {
        if options.index_storage_root.trim().is_empty() {
            options.index_storage_root = storage_root.to_owned();
        }
        let plan = source_registry::with_registry(storage_root, |registry| {
            registry.merged_search_plan_for_kind(
                &query,
                &scope_ids,
                &category_ids,
                options.fuzzy_level,
                options.source_kind,
            )
        })?;
        if !category_ids.is_empty() {
            if let Some(operation) = operation {
                operation.check_cancelled()?;
            }
            return Ok(LibrarySearchResult {
                items: plan.local_items,
                sources: Vec::new(),
            });
        }
        let source_passwords = plan
            .sources
            .iter()
            .map(|source| (source.source_id.clone(), source.password.clone()))
            .collect::<HashMap<_, _>>();
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let mut result = if plan.sources.is_empty() {
            LibrarySearchResult::default()
        } else {
            self.search(query, plan.sources, options, operation)?
        };
        let mut keys = HashSet::with_capacity(plan.local_items.len() + result.items.len());
        let mut merged = Vec::with_capacity(plan.local_items.len() + result.items.len());
        for mut item in plan.local_items.into_iter().chain(result.items) {
            let navigation_url = if item.share_url.is_empty() {
                &item.url
            } else {
                &item.share_url
            };
            let key = format!(
                "{}\0{}\0{}\0{}",
                item.source_id, navigation_url, item.folder_id, item.title
            );
            if keys.insert(key) {
                if let Ok(target) = handle_registry::resolve(&item.source_id) {
                    Self::mark_target_item(&mut item, &target);
                    merged.push(item);
                    continue;
                }
                let packaged_target = catalog::builtin_catalog()
                    .and_then(|catalog| catalog.target(&item.source_id))
                    .ok()
                    .filter(|target| {
                        !target.is_folder
                            && (target.share_url == item.share_url || target.share_url == item.url)
                    });
                if let Some(target) = packaged_target {
                    Self::mark_target_item(&mut item, &target);
                    item.source_id = handle_registry::register(target)?;
                } else {
                    let password = source_passwords
                        .get(&item.source_id)
                        .map(String::as_str)
                        .unwrap_or_default();
                    let canonical =
                        catalog_canonical_source_id(&plan.canonical_source_ids, &item.source_id)?;
                    self.register_remote_item(&mut item, password, canonical)?;
                }
                merged.push(item);
            }
        }
        result.items = merged;
        Ok(result)
    }

    fn catalog_describe(
        &self,
        storage_root: &str,
        node_id: String,
        item_ref: Option<CatalogItemRef>,
    ) -> CoreResult<LibraryDescription> {
        let target = self.catalog_target(storage_root, node_id, item_ref)?;
        let target = self.hydrate_single_software_target(target, None)?;
        if target.is_folder {
            return Err(CoreError::invalid("catalog describe 目标不是软件"));
        }
        self.describe(
            catalog::trusted_operation_source_id(&target.source_id),
            target.share_url,
            target.password,
        )
    }

    fn catalog_resolve(
        &self,
        storage_root: &str,
        node_id: String,
        item_ref: Option<CatalogItemRef>,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<LibraryResolved> {
        let target = self.catalog_target(storage_root, node_id, item_ref)?;
        let target = self.hydrate_single_software_target(target, operation)?;
        if target.is_folder {
            return Err(CoreError::invalid("catalog resolve 目标不是软件"));
        }
        self.resolve(
            target.source_id,
            target.share_url,
            target.password,
            operation,
        )
    }

    fn catalog_download(
        &self,
        storage_root: &str,
        node_id: String,
        item_ref: Option<CatalogItemRef>,
        destination_directory: String,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<LibraryDownloadResult> {
        let target = self.catalog_target(storage_root, node_id, item_ref)?;
        let target = self.hydrate_single_software_target(target, operation)?;
        if target.is_folder {
            return Err(CoreError::invalid("catalog download 目标不是软件"));
        }
        self.download(
            target.source_id,
            target.share_url,
            target.password,
            destination_directory,
            operation,
        )
    }

    fn registry_retest(
        &self,
        storage_root: &str,
        expected_generation: u64,
        source_ids: &[String],
    ) -> CoreResult<Value> {
        let plan = source_registry::with_registry(storage_root, |registry| {
            registry.retest_plan(expected_generation, source_ids)
        })?;
        let mut owner_order = Vec::new();
        let mut aggregated = HashMap::<String, (bool, Option<String>, usize, usize)>::new();
        for unit in plan.units {
            if !aggregated.contains_key(&unit.owner_id) {
                owner_order.push(unit.owner_id.clone());
                aggregated.insert(unit.owner_id.clone(), (true, None, 0, 0));
            }
            let aggregate = aggregated
                .get_mut(&unit.owner_id)
                .expect("owner inserted above");
            aggregate.2 = aggregate.2.saturating_add(1);
            if let Err(error) =
                browse::metadata(unit.source, self.policy.clone(), self.limiter.clone())
            {
                aggregate.0 = false;
                if error.code == "share_cancelled" {
                    aggregate.3 = aggregate.3.saturating_add(1);
                }
                aggregate.1.get_or_insert_with(|| error.code.to_owned());
            }
        }
        let results = owner_order
            .into_iter()
            .map(|source_id| {
                let (passed, first_error, unit_count, cancelled_count) = aggregated
                    .remove(&source_id)
                    .expect("ordered owner has aggregate");
                let error_code = if !passed && unit_count > 0 && cancelled_count == unit_count {
                    Some("share_cancelled".to_owned())
                } else {
                    first_error
                };
                source_registry::RetestResult {
                    source_id,
                    passed,
                    error_code,
                }
            })
            .collect::<Vec<_>>();
        let response = source_registry::with_registry(storage_root, |registry| {
            registry.commit_retests(plan.generation, results)
        })?;
        to_value(response)
            .map_err(|_| CoreError::new("internal_error", "来源重测响应序列化失败", false))
    }

    pub(crate) fn execute(
        &self,
        command: Command,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<Value> {
        let value = match command {
            Command::CatalogSourceShare {
                storage_root,
                node_ids,
            } => {
                return source_registry::with_registry(&storage_root, |registry| {
                    Ok(serde_json::json!({"lines": registry.source_share_lines(&node_ids)?}))
                });
            }
            Command::SourceSelectionExport {
                storage_root,
                destination_path,
                workspace_source_ids,
                catalog_node_ids,
                repository_mode,
            } => {
                return source_selection_export::export(
                    &storage_root,
                    &destination_path,
                    &workspace_source_ids,
                    &catalog_node_ids,
                    repository_mode,
                );
            }
            Command::IndexConfigure {
                storage_root,
                enabled,
                paths,
                categories,
                recursive,
            } => {
                return background_index::configure(
                    &storage_root,
                    enabled,
                    paths,
                    categories,
                    recursive,
                )
            }
            Command::IndexStatus { storage_root } => {
                return background_index::status(&storage_root)
            }
            Command::IndexStart {
                storage_root,
                operation_id,
                force,
                user_requested,
            } => {
                return background_index::start(
                    &storage_root,
                    &operation_id,
                    force,
                    user_requested,
                    self.policy.clone(),
                    self.limiter.clone(),
                )
            }
            Command::StaticIndexImport {
                storage_root,
                path,
                bytes_base64,
                name,
            } => {
                return static_index::import(&storage_root, &path, &bytes_base64, &name)
            }
            Command::StaticIndexList { storage_root } => {
                return static_index::list(&storage_root)
            }
            Command::StaticIndexSelect { storage_root, id } => {
                return static_index::select(&storage_root, &id)
            }
            Command::StaticIndexDelete { storage_root, id } => {
                return static_index::delete(&storage_root, &id)
            }
            Command::StaticIndexSetEnabled {
                storage_root,
                enabled,
            } => return static_index::set_enabled(&storage_root, enabled),
            Command::LibraryWorkspace {
                storage_root,
                mut request,
            } => {
                if let WorkspaceRequest::ImportText { text, category } = &request {
                    let (sources, mut failures) = workspace::parse_import_text(text, category)?;
                    let mut known = workspace::known_source_urls(&storage_root)?;
                    let mut ready = Vec::new();
                    let mut duplicates = 0;
                    for mut source in sources {
                        if !known.insert(source.share_url.clone()) {
                            duplicates += 1;
                            continue;
                        }
                        match self.probe(workspace::probe_source(&storage_root, &source)?) {
                            Ok(probe) => {
                                source.title = probe.source.title.chars().take(80).collect();
                                source.searchable &= probe.source.searchable;
                                ready.push(source);
                            }
                            Err(error) if error.code == "password_required" => {
                                // An encrypted directory may be added without its
                                // code; the first open prompts for it.
                                source.requires_code = true;
                                if source.title.trim().is_empty() {
                                    source.title =
                                        source.share_url.trim().chars().take(80).collect();
                                }
                                ready.push(source);
                            }
                            Err(error) => failures.push(
                                serde_json::json!({"code":error.code,"message":error.message}),
                            ),
                        }
                    }
                    let added = ready.len();
                    let snapshot = workspace::execute(
                        &storage_root,
                        WorkspaceRequest::UpsertSources { sources: ready },
                    )?;
                    return Ok(
                        serde_json::json!({"workspace":snapshot,"added":added,"duplicates":duplicates,"failures":failures}),
                    );
                }
                if let WorkspaceRequest::UpsertSource { source } = &mut request {
                    match self.probe(workspace::probe_source(&storage_root, source)?) {
                        Ok(probe) => {
                            if source.title.trim().is_empty() {
                                source.title = probe.source.title.chars().take(80).collect();
                            }
                            source.searchable &= probe.source.searchable;
                        }
                        Err(error) if error.code == "password_required" => {
                            source.requires_code = true;
                            if source.title.trim().is_empty() {
                                source.title =
                                    source.share_url.trim().chars().take(80).collect();
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
                return workspace::execute(&storage_root, request);
            }
            Command::LibraryWorkspaceCall {
                storage_root,
                command,
            } => {
                let command = workspace::attach_source_codes(&storage_root, *command)?;
                match command {
                    Command::LibraryBrowse {
                        source_id,
                        share_url,
                        scope_ref,
                        password,
                        page,
                        refresh,
                    } => {
                        let source = workspace::resolve_source(&storage_root, &source_id, "")?;
                        let requested = url::normalize_public_share_url(
                            &share_url,
                            &SecurityPolicy::Production,
                        )?;
                        let parent = if scope_ref.is_empty() {
                            (requested == source.share_url).then(|| handle_registry::ScopeParent {
                                domain: handle_registry::ScopeDomain::Workspace,
                                storage_root: storage_root.clone(),
                                parent_id: source_id.clone(),
                                parent_url: source.share_url.clone(),
                            })
                        } else {
                            let (target, binding) = handle_registry::resolve_scoped(&scope_ref)?;
                            let binding = binding
                                .ok_or_else(|| CoreError::invalid("目录引用缺少来源绑定"))?;
                            if binding.domain != handle_registry::ScopeDomain::Workspace
                                || std::fs::canonicalize(&binding.storage_root)
                                    .map_err(CoreError::io)?
                                    != std::fs::canonicalize(&storage_root)
                                        .map_err(CoreError::io)?
                                || binding.parent_id != source_id
                                || binding.parent_url != source.share_url
                                || !target.is_folder
                                || target.source_id != source_id
                                || target.share_url != requested
                            {
                                return Err(CoreError::invalid("目录引用与当前来源不匹配"));
                            }
                            Some(binding)
                        };
                        let mut folder = self.browse(BrowseRequest {
                            source_id: source_id.clone(),
                            share_url: requested,
                            password,
                            page,
                            refresh,
                        })?;
                        if let Some(parent) = parent {
                            bind_workspace_folder_items(&mut folder, &source, &parent)?;
                        }
                        return to_value(folder).map_err(|_| {
                            CoreError::new("internal_error", "软件目录响应序列化失败", false)
                        });
                    }
                    other => return self.execute(other, operation),
                }
            }
            Command::SourceRegistrySnapshot { storage_root } => {
                to_value(source_registry::with_registry(&storage_root, |registry| {
                    Ok(registry.snapshot())
                })?)
            }
            Command::SourceRegistryPage {
                storage_root,
                cursor,
                limit,
                query,
                category_id,
                kind,
                searchable,
                child_directory,
                built_in,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.page(source_registry::RegistryPageRequest {
                    cursor,
                    limit,
                    query,
                    category_id,
                    kind,
                    searchable,
                    child_directory,
                    built_in,
                })
            })?),
            Command::SourceRegistryImportPreview {
                storage_root,
                expected_generation,
                raw_text,
                category_id,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.preview_import_text(expected_generation, &raw_text, &category_id)
            })?),
            Command::SourceRegistryCommitImportPreview {
                storage_root,
                expected_generation,
                preview_id,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.commit_import_preview(expected_generation, &preview_id)
            })?),
            Command::SourceRegistryBatchImportText {
                storage_root,
                expected_generation,
                raw_text,
                category_id,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.batch_import_text(expected_generation, &raw_text, &category_id)
            })?),
            Command::SourceRegistryBatchImport {
                storage_root,
                expected_generation,
                sources,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.batch_import(expected_generation, sources)
            })?),
            Command::SourceRegistryRetest {
                storage_root,
                expected_generation,
                source_ids,
            } => return self.registry_retest(&storage_root, expected_generation, &source_ids),
            Command::SourceRegistryUpdateSource {
                storage_root,
                expected_generation,
                update,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.update_source(expected_generation, update)
            })?),
            Command::SourceRegistryNodeCategoriesSet {
                storage_root,
                expected_generation,
                node_id,
                categories,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                if let Some(result) = registry.set_repository_node_categories(
                    expected_generation,
                    &node_id,
                    &categories,
                )? {
                    return Ok(result);
                }
                registry.set_node_categories(expected_generation, &node_id, categories)
            })?),
            Command::SourceRegistryDeleteSources {
                storage_root,
                expected_generation,
                source_ids,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.delete_sources(expected_generation, source_ids)
            })?),
            Command::SourceRegistryCategoryUpsert {
                storage_root,
                expected_generation,
                category,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.upsert_category(expected_generation, category)
            })?),
            Command::SourceRegistryCategoryDelete {
                storage_root,
                expected_generation,
                category_id,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.delete_category(expected_generation, &category_id)
            })?),
            Command::SourceRegistryCategorySetMembers {
                storage_root,
                expected_generation,
                category_id,
                source_ids,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.set_category_members(expected_generation, &category_id, source_ids)
            })?),
            Command::SourceRegistryCompositeUpsert {
                storage_root,
                expected_generation,
                composite,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.upsert_composite(expected_generation, composite)
            })?),
            Command::SourceRegistryCompositeDelete {
                storage_root,
                expected_generation,
                source_id,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.delete_composite(expected_generation, &source_id)
            })?),
            Command::SourceRegistryRulesImport {
                storage_root,
                expected_generation,
                source_path,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.import_rules(expected_generation, &source_path)
            })?),
            Command::SourceRegistryRulesFetchImport {
                storage_root,
                expected_generation,
                rules_url,
            } => {
                // Do not keep the per-profile registry lock during DNS/TLS and
                // response streaming. A second CAS check during import makes
                // concurrent edits safe while snapshots and pages stay fast.
                source_registry::with_registry(&storage_root, |registry| {
                    registry.ensure_generation(expected_generation)
                })?;
                let bytes = source_registry::fetch_rules_bytes(&rules_url)?;
                to_value(source_registry::with_registry(&storage_root, |registry| {
                    registry.import_rules_bytes(expected_generation, &bytes)
                })?)
            }
            Command::SourceRegistryRulesExport {
                storage_root,
                expected_generation,
                destination_path,
                source_ids,
                include_credentials,
                credential_confirmation,
                repository_mode,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.export_rules(
                    expected_generation,
                    &destination_path,
                    &source_ids,
                    include_credentials,
                    &credential_confirmation,
                    repository_mode,
                )
            })?),
            Command::SourceRegistryExportSeed {
                storage_root,
                expected_generation,
                source_ids,
                manual_sources,
                base_seed_path,
                destination_path,
            } => Ok(source_registry::export_seed(
                storage_root,
                expected_generation,
                source_ids,
                manual_sources,
                base_seed_path,
                destination_path,
            )?),
            Command::SourceRegistryRedactSeed {
                source_path,
                destination_path,
            } => Ok(source_registry::redact_seed(source_path, destination_path)?),
            Command::SourceRegistryInitializeSeed {
                storage_root,
                seed_path,
            } => Ok(source_registry::initialize_seed(storage_root, seed_path)?),
            Command::SourceRegistryRestoreBackup {
                storage_root,
                expected_generation,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.restore_backup(expected_generation)
            })?),
            Command::SourceRegistryRestoreOfficial {
                storage_root,
                expected_generation,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.restore_official(expected_generation)
            })?),
            Command::SourceRegistryReset {
                storage_root,
                expected_generation,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.reset_all(expected_generation)
            })?),
            Command::LinkTokenize { text } => {
                Ok(json!({ "tokens": link_router::tokenize_links(&text)? }))
            }
            Command::WebInputResolve { input } => Ok(web_navigation::resolve(&input)),
            Command::LinkRoute {
                text,
                token_index,
                preference,
            } => to_value(self.route_text_link(&text, token_index, preference)?),
            Command::FragmentInspect { text } => Ok(fragment_transfer::inspect(&text)?),
            Command::FragmentResolve { text } => Ok(fragment_transfer::resolve_all(self, &text)?),
            Command::FragmentDownload {
                text,
                destination_directory,
                operation_id: _,
            } => Ok(fragment_transfer::download_all(
                self,
                &text,
                &destination_directory,
                operation,
            )?),
            Command::CatalogSummary { storage_root } => {
                to_value(source_registry::with_registry(&storage_root, |registry| {
                    registry.merged_catalog_summary()
                })?)
            }
            Command::CatalogPage {
                storage_root,
                parent_id,
                category_id,
                category_ids,
                query,
                cursor,
                limit,
            } => to_value(source_registry::with_registry(&storage_root, |registry| {
                registry.merged_catalog_page(CatalogPageRequest {
                    parent_id,
                    category_id,
                    category_ids,
                    query,
                    cursor,
                    limit,
                })
            })?),
            Command::CatalogBrowse {
                storage_root,
                node_id,
                item_ref,
                page,
                refresh,
            } => to_value(self.catalog_browse(&storage_root, node_id, item_ref, page, refresh)?),
            Command::CatalogMetadata {
                storage_root,
                node_id,
                item_ref,
            } => to_value(self.catalog_metadata(&storage_root, node_id, item_ref)?),
            Command::CatalogSearch {
                storage_root,
                query,
                scope_ids,
                category_ids,
                options,
                operation_id: _,
            } => to_value(self.catalog_search(
                &storage_root,
                query,
                scope_ids,
                category_ids,
                options,
                operation,
            )?),
            Command::CatalogSearchStart {
                storage_root,
                operation_id,
                query,
                scope_ids,
                category_ids,
                options,
            } => to_value(self.catalog_search_start(
                &storage_root,
                operation_id,
                query,
                scope_ids,
                category_ids,
                options,
            )?),
            Command::CatalogSearchRead {
                operation_id,
                after_cursor,
                ack_cursor,
                limit,
            }
            | Command::LibrarySearchRead {
                operation_id,
                after_cursor,
                ack_cursor,
                limit,
            } => to_value(search::read_incremental_search(
                &operation_id,
                after_cursor.as_deref(),
                ack_cursor.as_deref(),
                limit,
            )?),
            Command::CatalogSearchPause { operation_id }
            | Command::LibrarySearchPause { operation_id } => {
                to_value(search::pause_incremental_search(&operation_id)?)
            }
            Command::CatalogSearchResume { operation_id }
            | Command::LibrarySearchResume { operation_id } => {
                to_value(search::resume_incremental_search(&operation_id)?)
            }
            Command::CatalogSearchCancel { operation_id }
            | Command::LibrarySearchCancel { operation_id } => {
                to_value(search::cancel_incremental_search(&operation_id)?)
            }
            Command::CatalogSearchForget { operation_id }
            | Command::LibrarySearchForget { operation_id } => {
                to_value(search::forget_incremental_search(&operation_id)?)
            }
            Command::CatalogBrowseLink {
                storage_root,
                route_handle,
                page,
                refresh,
            } => to_value(self.catalog_browse_link(&storage_root, route_handle, page, refresh)?),
            Command::CatalogDescribe {
                storage_root,
                node_id,
                item_ref,
            } => to_value(self.catalog_describe(&storage_root, node_id, item_ref)?),
            Command::CatalogResolve {
                storage_root,
                node_id,
                item_ref,
            } => to_value(self.catalog_resolve(&storage_root, node_id, item_ref, operation)?),
            Command::CatalogDownload {
                storage_root,
                node_id,
                item_ref,
                destination_directory,
                operation_id: _,
            } => to_value(self.catalog_download(
                &storage_root,
                node_id,
                item_ref,
                destination_directory,
                operation,
            )?),
            Command::CatalogCollection {
                storage_root,
                action,
            } => to_value(self.catalog_collection(&storage_root, action)?),
            Command::CatalogCollect {
                storage_root,
                targets,
                recursive,
                operation_id: _,
            } => to_value(catalog_collect::collect(
                self,
                &storage_root,
                targets,
                recursive,
                operation,
            )?),
            Command::LibraryProbe { source } => to_value(self.probe(source)?),
            Command::LibraryVerifyConnection { origin, ua_preset } => to_value(
                connectivity::verify_connection(&origin, &ua_preset, &self.policy)?,
            ),
            Command::LibraryBrowse {
                source_id,
                share_url,
                scope_ref: _,
                password,
                page,
                refresh,
            } => to_value(self.browse(BrowseRequest {
                source_id,
                share_url,
                password,
                page,
                refresh,
            })?),
            Command::LibraryMetadata {
                source_id,
                share_url,
                password,
            } => to_value(self.metadata(source_id, share_url, password)?),
            Command::LibrarySearch {
                query,
                sources,
                options,
                operation_id: _,
            } => to_value(self.search(query, sources, options, operation)?),
            Command::LibrarySearchStart {
                operation_id,
                query,
                sources,
                options,
            } => to_value(search::start_incremental_search(
                &operation_id,
                query,
                sources,
                options,
                self.policy.clone(),
                self.limiter.clone(),
                Vec::new(),
                None,
            )?),
            Command::LibraryCollect { items, sources } => to_value(self.collect(items, sources)?),
            Command::LibraryResolve {
                source_id,
                share_url,
                password,
            } => to_value(self.resolve(source_id, share_url, password, operation)?),
            Command::LibraryDownload {
                source_id,
                share_url,
                password,
                destination_directory,
                operation_id: _,
            } => to_value(self.download(
                source_id,
                share_url,
                password,
                destination_directory,
                operation,
            )?),
            Command::LibraryDescribe {
                source_id,
                share_url,
                password,
            } => to_value(self.describe(source_id, share_url, password)?),
            Command::LibraryReadDocument { share_url } => {
                to_value(document::fetch_text(&share_url)?)
            }
            Command::LibraryFetchAsset { url, purpose } => {
                to_value(asset::fetch_asset(&url, purpose)?)
            }
            Command::LibraryRepackageAndroid { request } => {
                to_value(repackage_android::repackage_android(request)?)
            }
            Command::LibraryRepackageWindows { request } => {
                to_value(repackage_windows::repackage_windows(request)?)
            }
            _ => return Err(CoreError::invalid("不是公共软件库命令")),
        };
        value.map_err(|_| CoreError::new("internal_error", "软件库响应序列化失败", false))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_generated_incremental_search_uses_supplied_sources_and_forgets_journal() {
        let service = super::LibraryService::new();
        let start = service.execute(serde_json::from_value(serde_json::json!({
            "op": "library_search_start", "operationId": "generated-custom-source-test",
            "query": "T", "sources": [{"sourceId":"custom", "title":"Tools", "shareUrl":"https://www.lanzoux.com/bcustom"}]
        })).unwrap(), None).unwrap();
        let mut cursor = start["cursor"].as_str().unwrap().to_owned();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut completed = false;
        let mut found_source = false;
        while std::time::Instant::now() < deadline && !completed {
            let read = service
                .execute(
                    serde_json::from_value(serde_json::json!({
                        "op":"library_search_read", "operationId":"generated-custom-source-test",
                        "afterCursor":cursor, "ackCursor":cursor, "limit":1
                    }))
                    .unwrap(),
                    None,
                )
                .unwrap();
            for batch in read["batches"].as_array().unwrap() {
                for source in batch["sources"].as_array().unwrap() {
                    assert_eq!(source["sourceId"], "custom");
                    found_source = true;
                }
                completed |= batch["state"]["state"] == "succeeded";
            }
            cursor = read["cursor"].as_str().unwrap().to_owned();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(completed && found_source);
        let forgotten = service
            .execute(
                serde_json::from_value(serde_json::json!({
                    "op":"library_search_forget", "operationId":"generated-custom-source-test"
                }))
                .unwrap(),
                None,
            )
            .unwrap();
        assert_eq!(forgotten["forgotten"], true);
        let missing = service
            .execute(
                serde_json::from_value(serde_json::json!({
                    "op":"library_search_read", "operationId":"generated-custom-source-test"
                }))
                .unwrap(),
                None,
            )
            .unwrap_err();
        assert_eq!(missing.code, "operation_not_found");
    }
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };

    use super::{rate_limit::RateLimiter, resolve::DirectExchangeDelays, url, LibraryService};

    #[test]
    fn catalog_search_requires_canonical_source_identity() {
        let mut identities = std::collections::HashMap::new();
        identities.insert("catalog_encoded".to_owned(), "canonical::source".to_owned());
        assert_eq!(
            super::catalog_canonical_source_id(&identities, "catalog_encoded").unwrap(),
            "canonical::source"
        );
        assert!(super::catalog_canonical_source_id(&identities, "missing").is_err());
    }

    #[test]
    fn test_catalog_browse_uses_valid_stable_operation_identity_without_changing_target() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut count = 0;
            while count < 4 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        let mut request = [0_u8; 2048];
                        let size = stream.read(&mut request).unwrap();
                        let request = String::from_utf8_lossy(&request[..size]);
                        let body = if request.starts_with("GET /bfixture ") {
                            r#"<script>url:'/filemoreajax.php?file=9';var t='x';const data={'t':t,'uid':'1'};</script>"#
                        } else if request.starts_with("POST /filemoreajax.php?file=9 ") {
                            r#"{"zt":1,"text":[{"id":"app","name_all":"Fixture.apk"}]}"#
                        } else {
                            panic!(
                                "unexpected fixture request: {}",
                                request.lines().next().unwrap_or_default()
                            );
                        };
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        count += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(error) => panic!("local fixture: {error}"),
                }
            }
        });
        let root = tempfile::tempdir().unwrap();
        let target = super::handle_registry::HandleTarget {
            source_id: "https://github.com/owner/lzpmarket-fixture::source::YWJj".into(),
            title: "Fixture".into(),
            url: format!("{origin}/bfixture"),
            share_url: format!("{origin}/bfixture"),
            is_folder: true,
            single_software: false,
            password: "fixture-code".into(),
        };
        let handle = super::handle_registry::register(target.clone()).unwrap();
        let item_ref = super::CatalogItemRef {
            source_id: handle.clone(),
            title: "presentation".into(),
            url: "https://example.com/ignored".into(),
            share_url: String::new(),
            folder_id: String::new(),
            is_folder: true,
        };
        let service = LibraryService {
            policy: url::SecurityPolicy::Test { origin },
            limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
            exchange_delays: DirectExchangeDelays::ZERO,
        };
        let root_text = root.path().to_str().unwrap();
        let first =
            service.catalog_browse(root_text, String::new(), Some(item_ref.clone()), 1, false);
        let second = if first.is_ok() {
            Some(service.catalog_browse(root_text, String::new(), Some(item_ref), 1, false))
        } else {
            None
        };
        server.join().unwrap();
        let first = first.expect("catalog target must reach the local directory fixture");
        let second = second.unwrap().unwrap();
        assert_eq!(first.source_id, second.source_id);
        assert_ne!(first.source_id, target.source_id);
        let resolved = super::handle_registry::resolve(&handle).unwrap();
        assert_eq!(resolved.source_id, target.source_id);
        assert_eq!(resolved.url, target.url);
        assert_eq!(resolved.password, target.password);
    }

    #[test]
    fn test_library_url_rejects_non_https_and_untrusted_hosts() {
        let policy = url::SecurityPolicy::Production;
        assert!(url::validate_page_url("http://www.lanzouw.com/b123", &policy).is_err());
        assert!(url::validate_page_url("https://example.com/b123", &policy).is_err());
        assert!(url::validate_page_url("https://www.lanzoux.com/b123", &policy).is_ok());
    }

    #[test]
    fn test_library_describe_reads_file_introduction_without_credentials_in_output() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1_024];
            let _ = stream.read(&mut request);
            let body = r#"<div class="appdes">官网最新版链接：https://example.com/</div>"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let service = LibraryService {
            policy: url::SecurityPolicy::Test {
                origin: origin.clone(),
            },
            limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
            exchange_delays: DirectExchangeDelays::ZERO,
        };
        let result = service
            .describe(
                "source-one".to_owned(),
                format!("{origin}/file"),
                "not-returned".to_owned(),
            )
            .unwrap();
        assert_eq!(result.description, "官网最新版链接：https://example.com/");
        let json = serde_json::to_string(&result).unwrap();
        assert!(!json.contains("not-returned"));
        assert!(!json.to_ascii_lowercase().contains("password"));
        server.join().unwrap();
    }

    #[test]
    fn test_library_describe_uses_final_redirect_url_for_legacy_table_links() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 1_024];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]);
                if index == 0 {
                    assert!(request.starts_with("GET /s/original "));
                    stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /redirect/final/tool\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    ).unwrap();
                } else {
                    assert!(request.starts_with("GET /redirect/final/tool "));
                    let body = r#"<table><td><span>文件描述：</span><br>经典说明<br><a href="../docs/guide">查看文档</a></td></table>"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
        });
        let service = LibraryService {
            policy: url::SecurityPolicy::Test {
                origin: origin.clone(),
            },
            limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
            exchange_delays: DirectExchangeDelays::ZERO,
        };
        let result = service
            .describe(
                "source-one".to_owned(),
                format!("{origin}/s/original"),
                String::new(),
            )
            .unwrap();
        assert_eq!(
            result.description,
            format!("经典说明\n查看文档 {origin}/redirect/docs/guide")
        );
        server.join().unwrap();
    }

    #[test]
    fn test_library_describe_reads_folder_infos_links_relative_to_redirect_destination() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 1_024];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]);
                if index == 0 {
                    assert!(request.starts_with("GET /s/folder "));
                    stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /redirect/deep/folder\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                } else {
                    assert!(request.starts_with("GET /redirect/deep/folder "));
                    let body = r#"<div class="infos">目录简介：工具&amp;资料<br><a href="../docs/guide?x=1&amp;y=2">目录指南</a></div>
                        <div class="appdes">单文件简介不应优先</div>
                        <div id="info">目录备用<a href="/save">保存</a></div>
                        <script>url:'/filemoreajax.php?file=9';</script>"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
        });
        let service = LibraryService {
            policy: url::SecurityPolicy::Test {
                origin: origin.clone(),
            },
            limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
            exchange_delays: DirectExchangeDelays::ZERO,
        };
        let result = service
            .describe(
                "source-one".to_owned(),
                format!("{origin}/s/folder"),
                String::new(),
            )
            .unwrap();
        assert_eq!(
            result.description,
            format!("工具&资料\n目录指南 {origin}/redirect/docs/guide?x=1&y=2")
        );
        server.join().unwrap();
    }

    #[test]
    fn test_library_describe_recognizes_classic_directory_template_without_ajax_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1_024];
            let _ = stream.read(&mut request);
            let body = r#"<link href="/assets/img/t0.css">
                <link href="/assets/share/folder8.css">
                <div id="info">备用</div>
                <div class="user-radio">目录简介：经典目录</div>
                <div class="appdes">文件简介诱饵</div>"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let service = LibraryService {
            policy: url::SecurityPolicy::Test {
                origin: origin.clone(),
            },
            limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
            exchange_delays: DirectExchangeDelays::ZERO,
        };
        let result = service
            .describe(
                "source-one".to_owned(),
                format!("{origin}/s/classic-folder"),
                String::new(),
            )
            .unwrap();
        assert_eq!(result.description, "经典目录");
        server.join().unwrap();
    }

    #[test]
    fn test_library_download_resolves_and_atomically_writes_real_file() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]);
                let body = match index {
                    0 => r#"<title>工具.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#
                        .to_owned(),
                    1 => {
                        assert!(request.contains("p=secret"));
                        format!(r#"{{"zt":1,"url":"{server_origin}/file/tool.apk"}}"#)
                    }
                    _ => "payload".to_owned(),
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let service = LibraryService {
            policy: url::SecurityPolicy::Test {
                origin: origin.clone(),
            },
            limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
            exchange_delays: DirectExchangeDelays::ZERO,
        };
        let directory = tempfile::tempdir().unwrap();
        let operation = crate::operation::begin(
            Some("library-download-integration-test"),
            crate::operation::OperationKind::Download,
        )
        .unwrap()
        .unwrap();

        let result = service
            .download(
                "source-one".to_owned(),
                format!("{origin}/share"),
                "secret".to_owned(),
                directory.path().to_string_lossy().into_owned(),
                Some(&operation),
            )
            .unwrap();

        // The CDN basename outranks the page title once the payload response is
        // observed, matching LanzouPlus `applyResolvedDownloadMetadata`.
        assert_eq!(result.file_name, "tool.apk");
        assert_eq!(result.bytes_written, 7);
        assert_eq!(std::fs::read(&result.path).unwrap(), b"payload");
        assert!(!serde_json::to_string(&result).unwrap().contains("secret"));
        assert_eq!(
            directory.path().read_dir().unwrap().count(),
            1,
            "successful publication must not leave a .part file"
        );
        operation.finish_success();
        crate::operation::forget("library-download-integration-test").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn test_library_download_cancellation_removes_partial_file() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                if index == 2 {
                    let total = 512 * 1024;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    stream.write_all(&vec![b'a'; 64 * 1024]).unwrap();
                    thread::sleep(Duration::from_millis(500));
                    let _ = stream.write_all(&vec![b'b'; total - 64 * 1024]);
                    continue;
                }
                let body = if index == 0 {
                    r#"<title>cancel.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#
                        .to_owned()
                } else {
                    format!(r#"{{"zt":1,"url":"{server_origin}/file/cancel.apk"}}"#)
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let service = LibraryService {
            policy: url::SecurityPolicy::Test {
                origin: origin.clone(),
            },
            limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
            exchange_delays: DirectExchangeDelays::ZERO,
        };
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().to_string_lossy().into_owned();
        let operation = crate::operation::begin(
            Some("library-download-cancel-test"),
            crate::operation::OperationKind::Download,
        )
        .unwrap()
        .unwrap();
        let worker_operation = operation.clone();
        let worker = thread::spawn(move || {
            let result = service.download(
                "source-one".to_owned(),
                format!("{origin}/share"),
                String::new(),
                destination,
                Some(&worker_operation),
            );
            worker_operation.finish_result(&result);
            result
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let status = crate::operation::status("library-download-cancel-test").unwrap();
            if status["bytesTransferred"].as_u64().unwrap_or(0) > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        crate::operation::cancel_with_preserve("library-download-cancel-test", false).unwrap();
        let error = worker.join().unwrap().unwrap_err();

        assert_eq!(error.code, "cancelled");
        assert_eq!(directory.path().read_dir().unwrap().count(), 0);
        let status = crate::operation::status("library-download-cancel-test").unwrap();
        assert_eq!(status["state"], "cancelled");
        crate::operation::forget("library-download-cancel-test").unwrap();
        server.join().unwrap();
    }
}
