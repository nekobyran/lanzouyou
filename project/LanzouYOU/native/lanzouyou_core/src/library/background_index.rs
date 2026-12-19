//! Automatic directory indexing, independent of the search backend mask.
use super::{
    catalog, handle_registry,
    model::LibrarySource,
    rate_limit::RateLimiter,
    search,
    search_index::{self, SearchIndexStore},
    source_registry,
    url::SecurityPolicy,
    workspace,
};
use crate::{
    error::{CoreError, CoreResult},
    operation::{self, OperationHandle, OperationKind},
};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackgroundIndexPath {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteScope {
    id: String,
    parent_kind: String,
    parent_id: String,
    parent_url: String,
    url: String,
    title: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexFailure {
    source_id: String,
    title: String,
    code: String,
    message: String,
    retriable: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct State {
    enabled: bool,
    generation: u64,
    paths: Vec<BackgroundIndexPath>,
    categories: Vec<String>,
    recursive: bool,
    remotes: Vec<RemoteScope>,
    next_remote: u64,
    completed: HashMap<String, u64>,
    state: String,
    total: usize,
    failures: Vec<IndexFailure>,
    operation_id: String,
    last_attempt: u64,
    last_success: u64,
    last_attempt_day: String,
    last_success_day: String,
}
impl Default for State {
    fn default() -> Self {
        Self {
            enabled: false,
            generation: 0,
            paths: Vec::new(),
            categories: Vec::new(),
            recursive: false,
            remotes: Vec::new(),
            next_remote: 1,
            completed: HashMap::new(),
            state: "idle".into(),
            total: 0,
            failures: Vec::new(),
            operation_id: String::new(),
            last_attempt: 0,
            last_success: 0,
            last_attempt_day: String::new(),
            last_success_day: String::new(),
        }
    }
}
struct Runtime {
    state: State,
    operation: Option<OperationHandle>,
}
static RUNTIMES: Lazy<Mutex<HashMap<PathBuf, Arc<Mutex<Runtime>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn state_path(root: &str) -> CoreResult<PathBuf> {
    let path = source_registry::validate_absolute_path(Path::new(root), "storageRoot")?;
    fs::create_dir_all(&path).map_err(CoreError::io)?;
    Ok(fs::canonicalize(path)
        .map_err(CoreError::io)?
        .join("data")
        .join("library")
        .join("background-index.json"))
}
fn save(path: &Path, state: &State) -> CoreResult<()> {
    let bytes = serde_json::to_vec(state).map_err(|_| CoreError::parse("索引状态序列化失败"))?;
    source_registry::atomic_write(path, &bytes, false)
}
fn runtime(root: &str) -> CoreResult<Arc<Mutex<Runtime>>> {
    let path = state_path(root)?;
    let mut all = RUNTIMES
        .lock()
        .map_err(|_| CoreError::invalid("索引状态不可用"))?;
    if let Some(value) = all.get(&path) {
        return Ok(value.clone());
    }
    let mut state: State = if path.is_file() {
        serde_json::from_slice(&fs::read(&path).map_err(CoreError::io)?)
            .map_err(|_| CoreError::parse("索引状态无效"))?
    } else {
        State::default()
    };
    if state.state == "running" || state.state == "paused" {
        state.state = "interrupted".into();
        state.operation_id.clear();
    }
    let entry = Arc::new(Mutex::new(Runtime {
        state,
        operation: None,
    }));
    all.insert(path, entry.clone());
    Ok(entry)
}
fn snapshot(state: &State) -> Value {
    json!({"enabled":state.enabled,"generation":state.generation,"paths":state.paths,
        "categories":state.categories,"recursive":state.recursive,"state":state.state,
        "completed":state.completed.len().min(state.total),"total":state.total,"failures":state.failures,
        "operationId":state.operation_id,"lastAttempt":state.last_attempt,"lastSuccess":state.last_success})
}

fn parent(root: &str, kind: &str, id: &str) -> CoreResult<LibrarySource> {
    if kind == "workspace" {
        return workspace::resolve_source(root, id, "");
    }
    let target =
        source_registry::with_registry(root, |registry| registry.merged_catalog_target(id, None))?;
    if !target.is_folder {
        return Err(CoreError::invalid("索引来源不是目录"));
    }
    Ok(LibrarySource {
        source_id: catalog::trusted_operation_source_id(&target.source_id),
        title: target.title,
        share_url: if target.share_url.is_empty() {
            target.url
        } else {
            target.share_url
        },
        password: target.password,
    })
}

fn remote_from_handle(root: &str, id: &str, number: u64) -> CoreResult<RemoteScope> {
    let (target, binding) = handle_registry::resolve_scoped(id)?;
    let binding = binding.ok_or_else(|| CoreError::invalid("索引目录缺少可信来源"))?;
    let selected_root = fs::canonicalize(root).map_err(CoreError::io)?;
    let bound_root = fs::canonicalize(&binding.storage_root).map_err(CoreError::io)?;
    if selected_root != bound_root {
        return Err(CoreError::invalid("索引目录不属于当前工作区"));
    }
    if !target.is_folder {
        return Err(CoreError::invalid("索引范围必须是目录"));
    }
    let kind = match binding.domain {
        handle_registry::ScopeDomain::Workspace => "workspace",
        handle_registry::ScopeDomain::Catalog => "catalog",
    };
    let source = parent(root, kind, &binding.parent_id)?;
    if source.share_url != binding.parent_url {
        return Err(CoreError::invalid("索引目录的来源已更改"));
    }
    Ok(RemoteScope {
        id: format!("index-scope:{number}"),
        parent_kind: kind.into(),
        parent_id: binding.parent_id,
        parent_url: binding.parent_url,
        url: if target.share_url.is_empty() {
            target.url
        } else {
            target.share_url
        },
        title: target.title,
    })
}

struct WorkTarget {
    domain: &'static str,
    source: LibrarySource,
}

fn key(target: &WorkTarget, recursive: bool) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        target.domain, target.source.source_id, target.source.share_url, recursive
    )
}

fn plan(root: &str, state: &State) -> CoreResult<Vec<WorkTarget>> {
    let all = state.paths.is_empty();
    let mut output = Vec::new();
    let has_workspace = all
        || state
            .paths
            .iter()
            .any(|path| path.kind == "workspace" || path.kind == "remote");
    let workspace_file = Path::new(root)
        .join("data")
        .join("library")
        .join("workspace.json");
    let workspaces = if has_workspace && workspace_file.is_file() {
        workspace::index_sources(root)?
    } else {
        Vec::new()
    };
    for (source, category) in &workspaces {
        let selected = all
            || state
                .paths
                .iter()
                .any(|path| path.kind == "workspace" && path.id == source.source_id);
        if selected
            && source_registry::categories_match(std::slice::from_ref(category), &state.categories)
        {
            output.push(WorkTarget {
                domain: "workspace",
                source: source.clone(),
            });
        }
    }
    for path in state.paths.iter().filter(|path| path.kind == "workspace") {
        if !workspaces
            .iter()
            .any(|(source, _)| source.source_id == path.id)
        {
            return Err(CoreError::invalid("工作区索引来源不存在"));
        }
    }
    let catalog_paths: Vec<_> = state
        .paths
        .iter()
        .filter(|path| path.kind == "catalog")
        .map(|path| path.id.clone())
        .collect();
    if all || !catalog_paths.is_empty() {
        output.extend(
            source_registry::with_registry(root, |registry| {
                registry.index_sources(&catalog_paths, &state.categories)
            })?
            .into_iter()
            .map(|source| WorkTarget {
                domain: "catalog",
                source,
            }),
        );
    }
    for path in state.paths.iter().filter(|path| path.kind == "remote") {
        let remote = state
            .remotes
            .iter()
            .find(|item| item.id == path.id)
            .ok_or_else(|| CoreError::invalid("索引目录引用不存在"))?;
        let source = parent(root, &remote.parent_kind, &remote.parent_id)?;
        if source.share_url != remote.parent_url {
            return Err(CoreError::invalid("索引目录的来源已更改"));
        }
        if remote.parent_kind == "workspace" {
            let category = workspaces
                .iter()
                .find(|(entry, _)| entry.source_id == remote.parent_id)
                .map(|(_, category)| category)
                .ok_or_else(|| CoreError::invalid("索引目录来源已移除"))?;
            if !source_registry::categories_match(std::slice::from_ref(category), &state.categories)
            {
                continue;
            }
        } else if !state.categories.is_empty() {
            // A selected remote child has no authored catalog label of its own.
            continue;
        }
        output.push(WorkTarget {
            domain: if remote.parent_kind == "workspace" {
                "workspace"
            } else {
                "catalog"
            },
            source: LibrarySource {
                source_id: source.source_id,
                title: remote.title.clone(),
                share_url: remote.url.clone(),
                password: source.password,
            },
        });
    }
    let mut seen = HashSet::new();
    output.retain(|source| seen.insert(key(source, state.recursive)));
    Ok(output)
}

pub(crate) fn configure(
    root: &str,
    enabled: bool,
    mut paths: Vec<BackgroundIndexPath>,
    categories: Vec<String>,
    recursive: bool,
) -> CoreResult<Value> {
    let path = state_path(root)?;
    let shared = runtime(root)?;
    let mut guard = shared
        .lock()
        .map_err(|_| CoreError::invalid("索引状态不可用"))?;
    let mut next = guard.state.clone();
    for item in &mut paths {
        match item.kind.as_str() {
            "workspace" => {
                item.name = parent(root, "workspace", &item.id)?.title;
            }
            "catalog" => {
                item.name = source_registry::with_registry(root, |registry| {
                    registry
                        .all_catalog_nodes()?
                        .into_iter()
                        .find(|node| node.id == item.id)
                        .map(|node| node.title)
                        .ok_or_else(|| CoreError::invalid("目录索引范围不存在"))
                })?;
            }
            "remote" => {
                if let Some(remote) = next.remotes.iter().find(|remote| remote.id == item.id) {
                    item.name = remote.title.clone();
                } else {
                    let remote = remote_from_handle(root, &item.id, next.next_remote)?;
                    next.next_remote += 1;
                    item.id = remote.id.clone();
                    item.name = remote.title.clone();
                    next.remotes.push(remote);
                }
            }
            _ => return Err(CoreError::invalid("索引范围类型无效")),
        }
    }
    next.paths = paths;
    next.categories = source_registry::normalize_categories(categories.iter());
    next.enabled = enabled;
    next.recursive = recursive;
    match plan(root, &next) {
        Ok(sources) => {
            let keys: HashSet<_> = sources
                .iter()
                .map(|source| key(source, recursive))
                .collect();
            next.completed.retain(|item, _| keys.contains(item));
            next.total = sources.len();
            next.state = "idle".into();
        }
        Err(error) if error.code == "repository_cache_missing" => {
            next.completed.clear();
            next.total = 0;
            next.state = "pending".into();
        }
        Err(error) => return Err(error),
    }
    next.generation += 1;
    next.operation_id.clear();
    next.failures.clear();
    save(&path, &next)?;
    if let Some(operation) = guard.operation.take() {
        operation.request_cancel();
    }
    guard.state = next;
    Ok(snapshot(&guard.state))
}

pub(crate) fn status(root: &str) -> CoreResult<Value> {
    let shared = runtime(root)?;
    let guard = shared
        .lock()
        .map_err(|_| CoreError::invalid("索引状态不可用"))?;
    let mut value = snapshot(&guard.state);
    if let Some(operation) = &guard.operation {
        match operation.status().state {
            operation::OperationState::Paused => value["state"] = json!("paused"),
            operation::OperationState::Cancelling => value["state"] = json!("cancelling"),
            _ => {}
        }
    }
    Ok(value)
}

pub(crate) fn cancel_if_present(id: &str) -> CoreResult<()> {
    let runtimes: Vec<_> = RUNTIMES
        .lock()
        .map_err(|_| CoreError::invalid("索引状态不可用"))?
        .values()
        .cloned()
        .collect();
    for runtime in runtimes {
        let guard = runtime
            .lock()
            .map_err(|_| CoreError::invalid("索引状态不可用"))?;
        if let Some(operation) = &guard.operation {
            if operation.operation_id() == id {
                operation.request_cancel();
                break;
            }
        }
    }
    Ok(())
}

pub(crate) fn start(
    root: &str,
    id: &str,
    force: bool,
    user_requested: bool,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
) -> CoreResult<Value> {
    let path = state_path(root)?;
    let shared = runtime(root)?;
    let mut guard = shared
        .lock()
        .map_err(|_| CoreError::invalid("索引状态不可用"))?;
    if !user_requested && !guard.state.enabled {
        return Ok(snapshot(&guard.state));
    }
    if guard
        .operation
        .as_ref()
        .is_some_and(|op| !op.status().state.is_terminal())
    {
        return Err(CoreError::invalid("索引正在运行"));
    }
    let sources = match plan(root, &guard.state) {
        Ok(sources) => Some(sources),
        Err(error) if error.code == "repository_cache_missing" => None,
        Err(error) => return Err(error),
    };
    if sources.as_ref().is_some_and(Vec::is_empty) && !guard.state.paths.is_empty() {
        return if user_requested {
            Err(CoreError::invalid("所选索引范围没有可更新的目录"))
        } else {
            Ok(snapshot(&guard.state))
        };
    }
    let now = search_index::now_ms();
    guard
        .state
        .completed
        .retain(|_, at| now.saturating_sub(*at) <= 30 * 24 * 60 * 60 * 1000);
    let day = local_day();
    let all_complete = sources.as_ref().is_some_and(|sources| {
        sources.iter().all(|source| {
            guard
                .state
                .completed
                .contains_key(&key(source, guard.state.recursive))
        })
    });
    if !user_requested
        && all_complete
        && (guard.state.last_attempt_day == day || guard.state.last_success_day == day)
    {
        return Ok(snapshot(&guard.state));
    }
    if force {
        guard.state.completed.clear();
    }
    let recursive = guard.state.recursive;
    let pending = sources.map(|sources| {
        sources
            .into_iter()
            .filter(|source| !guard.state.completed.contains_key(&key(source, recursive)))
            .collect::<Vec<_>>()
    });
    let operation = operation::begin(Some(id), OperationKind::LibraryIndex)?
        .ok_or_else(|| CoreError::invalid("索引操作未注册"))?;
    operation.set_total_units(pending.as_ref().map_or(0, Vec::len));
    guard.state.generation += 1;
    let generation = guard.state.generation;
    guard.state.state = "running".into();
    guard.state.operation_id = id.to_owned();
    guard.state.failures.clear();
    guard.state.last_attempt = now;
    guard.state.last_attempt_day = day;
    guard.operation = Some(operation.clone());
    if let Err(error) = save(&path, &guard.state) {
        operation.finish_failed();
        guard.operation = None;
        guard.state.state = "failed".into();
        return Err(error);
    }
    let initial = snapshot(&guard.state);
    drop(guard);
    let worker_root = root.to_owned();
    let worker_path = path.clone();
    let worker_shared = shared.clone();
    let spawn = thread::Builder::new()
        .name("library-background-index".into())
        .spawn(move || {
            run(
                &worker_root,
                &worker_path,
                worker_shared,
                generation,
                pending,
                recursive,
                force,
                policy,
                limiter,
                operation,
            );
        });
    if let Err(error) = spawn {
        let mut guard = shared
            .lock()
            .map_err(|_| CoreError::invalid("索引状态不可用"))?;
        if let Some(operation) = guard.operation.take() {
            operation.finish_failed();
        }
        guard.state.state = "failed".into();
        save(&path, &guard.state)?;
        return Err(CoreError::io(error));
    }
    Ok(initial)
}

#[allow(clippy::too_many_arguments)]
fn run(
    root: &str,
    path: &Path,
    shared: Arc<Mutex<Runtime>>,
    generation: u64,
    sources: Option<Vec<WorkTarget>>,
    recursive: bool,
    force: bool,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    operation: OperationHandle,
) {
    let result = (|| -> CoreResult<()> {
        let (has_catalog, selections) = {
            let guard = shared
                .lock()
                .map_err(|_| CoreError::invalid("索引状态不可用"))?;
            let selected = guard
                .state
                .paths
                .iter()
                .filter(|path| path.kind == "catalog")
                .map(|path| path.id.clone())
                .collect::<Vec<_>>();
            (
                guard.state.paths.is_empty() || !selected.is_empty(),
                selected,
            )
        };
        let sources = if has_catalog {
            let repositories = source_registry::with_registry(root, |registry| {
                registry.index_repositories(&selections)
            })?;
            for url in repositories {
                operation.wait_for_transfer()?;
                crate::lzpmarket::execute(crate::lzpmarket::LzpMarketAction::Read {
                    storage_root: root.to_owned(),
                    url,
                    force: false,
                })?;
            }
            operation.wait_for_transfer()?;
            let mut guard = shared
                .lock()
                .map_err(|_| CoreError::invalid("索引状态不可用"))?;
            if guard.state.generation != generation {
                return Err(CoreError::cancelled());
            }
            let sources = plan(root, &guard.state)?;
            guard.state.total = sources.len();
            let keys: HashSet<_> = sources
                .iter()
                .map(|source| key(source, recursive))
                .collect();
            guard.state.completed.retain(|item, _| keys.contains(item));
            let sources = sources
                .into_iter()
                .filter(|source| !guard.state.completed.contains_key(&key(source, recursive)))
                .collect::<Vec<_>>();
            operation.set_total_units(sources.len());
            save(path, &guard.state)?;
            sources
        } else {
            sources.ok_or_else(|| CoreError::invalid("索引范围尚未解析"))?
        };
        if force {
            let guard = shared
                .lock()
                .map_err(|_| CoreError::invalid("索引状态不可用"))?;
            if guard.state.generation != generation {
                return Err(CoreError::cancelled());
            }
            operation.check_cancelled()?;
            for target in &sources {
                let storage = if target.domain == "workspace" {
                    workspace::index_root(root)?
                } else {
                    root.to_owned()
                };
                let store = SearchIndexStore::open(&storage, 30)?
                    .ok_or_else(|| CoreError::invalid("索引目录不可用"))?;
                store.clear_scope(&target.source, recursive, &policy)?;
            }
        }
        let mut failed = false;
        for target in sources {
            operation.wait_for_transfer()?;
            let storage = if target.domain == "workspace" {
                workspace::index_root(root)?
            } else {
                root.to_owned()
            };
            let store = SearchIndexStore::open(&storage, 30)?
                .ok_or_else(|| CoreError::invalid("索引目录不可用"))?;
            let source = &target.source;
            let publish = |entries: &[search_index::IndexEntry]| -> CoreResult<()> {
                operation.wait_for_transfer()?;
                let guard = shared
                    .lock()
                    .map_err(|_| CoreError::invalid("索引状态不可用"))?;
                if guard.state.generation != generation {
                    return Err(CoreError::cancelled());
                }
                operation.check_cancelled()?;
                store.store_partial(
                    source,
                    recursive,
                    &source.title,
                    entries,
                    &policy,
                    search_index::now_ms(),
                )
            };
            let result = search::index_scope(
                source,
                recursive,
                &policy,
                limiter.clone(),
                &operation,
                &publish,
            );
            operation.wait_for_transfer()?;
            let mut guard = shared
                .lock()
                .map_err(|_| CoreError::invalid("索引状态不可用"))?;
            if guard.state.generation != generation {
                return Err(CoreError::cancelled());
            }
            operation.check_cancelled()?;
            match result {
                Ok((title, entries)) => {
                    store.store(
                        source,
                        recursive,
                        true,
                        &title,
                        &entries,
                        &policy,
                        search_index::now_ms(),
                    )?;
                    guard
                        .state
                        .completed
                        .insert(key(&target, recursive), search_index::now_ms());
                    operation.complete_unit(entries.len());
                }
                Err(error) if error.code == "cancelled" => return Err(error),
                Err(error) => {
                    failed = true;
                    let error = super::security::sanitize_access_code_error(
                        error,
                        !source.password.is_empty(),
                    );
                    guard.state.failures.push(IndexFailure {
                        source_id: source.source_id.clone(),
                        title: source.title.clone(),
                        code: error.code.to_owned(),
                        message: error.message,
                        retriable: error.retriable,
                    });
                }
            }
            save(path, &guard.state)?;
        }
        if failed {
            Err(CoreError::remote("部分目录索引失败", true))
        } else {
            Ok(())
        }
    })();
    operation.finish_result(&result);
    if let Ok(mut guard) = shared.lock() {
        if guard.state.generation == generation {
            if let Err(error) = &result {
                if error.code != "cancelled" && guard.state.failures.is_empty() {
                    let error = super::security::sanitize_access_code_error(error.clone(), true);
                    guard.state.failures.push(IndexFailure {
                        source_id: String::new(),
                        title: String::new(),
                        code: error.code.to_owned(),
                        message: error.message,
                        retriable: error.retriable,
                    });
                }
            }
            guard.state.state = match operation.status().state {
                operation::OperationState::Succeeded => {
                    guard.state.last_success = search_index::now_ms();
                    guard.state.last_success_day = local_day();
                    "succeeded"
                }
                operation::OperationState::Cancelled => "cancelled",
                _ => "failed",
            }
            .into();
            guard.operation = None;
            let _ = save(path, &guard.state);
        }
    }
}

#[cfg(windows)]
fn local_day() -> String {
    let mut now = unsafe { std::mem::zeroed::<windows_sys::Win32::Foundation::SYSTEMTIME>() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now) };
    format!("{:04}-{:02}-{:02}", now.wYear, now.wMonth, now.wDay)
}

#[cfg(unix)]
fn local_day() -> String {
    let timestamp = unsafe { libc::time(std::ptr::null_mut()) };
    let mut local = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe { libc::localtime_r(&timestamp, &mut local) };
    format!(
        "{:04}-{:02}-{:02}",
        local.tm_year + 1900,
        local.tm_mon + 1,
        local.tm_mday
    )
}
