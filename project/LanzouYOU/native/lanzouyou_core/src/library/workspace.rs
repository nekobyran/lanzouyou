use super::{browse, source_registry, url, LibraryItem, LibrarySearchOptions, LibrarySource};
use crate::{
    error::{CoreError, CoreResult},
    model::Command,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(super) static WORKSPACE_WRITES: Mutex<()> = Mutex::new(());

/// Strict v2 rule files and the software-library workspace share one source
/// ceiling so an import can never silently exceed the registry contract.
const MAX_RULE_BYTES: u64 = 512 * 1024;
const MAX_WORKSPACE_SOURCES: usize = 4_096;
/// Must stay identical to `source_registry::RULE_VERSION`; the workspace reads
/// and writes the same strict v2 document instead of inventing a format.
const RULE_VERSION: u32 = 2;
/// Exact confirmation string required before access codes leave the device,
/// identical to the SourceRegistry export contract.
const CREDENTIAL_EXPORT_CONFIRMATION: &str = "export-source-access-codes";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkspaceSourceDraft {
    #[serde(default)]
    pub(crate) source_id: String,
    pub(crate) title: String,
    pub(crate) share_url: String,
    #[serde(default)]
    pub(crate) access_code: Option<String>,
    #[serde(default = "enabled")]
    pub(crate) searchable: bool,
    #[serde(default)]
    pub(crate) recommended: bool,
    #[serde(default)]
    pub(crate) category: String,
    /// Access code still required, even though no code is stored yet. An
    /// encrypted directory may be added without its code and prompt on open.
    #[serde(default)]
    pub(crate) requires_code: bool,
}
fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct WorkspacePreferences {
    pub(crate) theme_mode: String,
    pub(crate) search_scope: String,
    pub(crate) home_search_default: String,
    pub(crate) search: LibrarySearchOptions,
    pub(crate) view_creation_rate: u32,
    pub(crate) grid_view: bool,
    pub(crate) show_description: bool,
    pub(crate) download_directory: String,
}
impl Default for WorkspacePreferences {
    fn default() -> Self {
        Self {
            theme_mode: "system".into(),
            search_scope: "all".into(),
            home_search_default: "lanzou".into(),
            search: LibrarySearchOptions::default(),
            view_creation_rate: 1000,
            grid_view: true,
            show_description: true,
            download_directory: String::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum WorkspaceRequest {
    Initialize {
        sources: Vec<WorkspaceSourceDraft>,
        preferences: WorkspacePreferences,
    },
    Snapshot,
    SearchSources {
        query: String,
        #[serde(rename = "sourceKind", default)]
        source_kind: super::model::SourceKind,
        #[serde(rename = "sourceIds", default)]
        source_ids: Vec<String>,
        #[serde(default)]
        categories: Vec<String>,
        #[serde(rename = "fuzzyLevel", default)]
        fuzzy_level: u8,
    },
    SavePreferences {
        preferences: WorkspacePreferences,
    },
    UpsertSource {
        source: WorkspaceSourceDraft,
    },
    UpsertSources {
        sources: Vec<WorkspaceSourceDraft>,
    },
    ImportText {
        text: String,
        category: String,
    },
    ImportRulesFile {
        #[serde(rename = "sourcePath")]
        source_path: String,
    },
    ImportRulesUrl {
        #[serde(rename = "rulesUrl")]
        rules_url: String,
    },
    ExportRules {
        #[serde(rename = "destinationPath")]
        destination_path: String,
        #[serde(rename = "includeAccessCodes", default)]
        include_access_codes: bool,
        #[serde(default)]
        confirmation: String,
    },
    ShareSource {
        #[serde(rename = "sourceId")]
        source_id: String,
        #[serde(rename = "shareUrl")]
        share_url: String,
    },
    RemoveSources {
        #[serde(rename = "sourceIds")]
        source_ids: Vec<String>,
    },
    Favorite {
        item: LibraryItem,
        selected: bool,
    },
    RecordRecent {
        item: LibraryItem,
    },
    RecordSearch {
        query: String,
    },
    ClearRecent,
    ClearSearchHistory,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkspaceDocument {
    schema_version: u32,
    generation: u64,
    next_source: u64,
    preferences: WorkspacePreferences,
    sources: Vec<WorkspaceSourceDraft>,
    favorites: Vec<LibraryItem>,
    recent: Vec<LibraryItem>,
    search_history: Vec<String>,
}

fn path(root: &str) -> CoreResult<PathBuf> {
    Ok(
        source_registry::validate_absolute_path(Path::new(root), "storageRoot")?
            .join("data")
            .join("library")
            .join("workspace.json"),
    )
}
/// Read the workspace and report whether a legacy search preference was
/// rewritten in memory, so the caller can persist the migrated document once.
fn read(path: &Path) -> CoreResult<(WorkspaceDocument, bool)> {
    let bytes = fs::read(path).map_err(CoreError::io)?;
    let mut value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| CoreError::parse("软件库工作区数据无效，请保留当前数据并重试"))?;
    let migrated = migrate_legacy_search_preferences(&mut value);
    let document: WorkspaceDocument = serde_json::from_value(value)
        .map_err(|_| CoreError::parse("软件库工作区数据无效，请保留当前数据并重试"))?;
    if document.schema_version != 1 {
        return Err(CoreError::parse("软件库工作区版本不支持"));
    }
    Ok((document, migrated))
}

/// One-way migration of the only persisted `search` preference object still on
/// disk. The wire schema accepts just `fuzzyLevel`/`modeMask`; older workspace
/// files carry `fuzzy`/`apiOnly`/`apiSearch`. Mapping:
/// - `fuzzy` true -> level 3, false -> 0 (only when `fuzzyLevel` is absent)
/// - `apiOnly` true -> mask 1 (API only)
/// - `apiSearch` true -> mask 7 (all backends, API opt-in)
/// - otherwise -> mask 6 (directory + index, preserving "no API preference")
fn migrate_legacy_search_preferences(value: &mut Value) -> bool {
    let Some(search) = value
        .get_mut("preferences")
        .and_then(|preferences| preferences.get_mut("search"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let legacy_fuzzy = search.remove("fuzzy");
    let legacy_api_only = search.remove("apiOnly");
    let legacy_api_search = search.remove("apiSearch");
    if legacy_fuzzy.is_none() && legacy_api_only.is_none() && legacy_api_search.is_none() {
        return false;
    }
    if !search.contains_key("fuzzyLevel") {
        if let Some(fuzzy) = legacy_fuzzy {
            let level = if fuzzy.as_bool().unwrap_or(false) {
                3
            } else {
                0
            };
            search.insert("fuzzyLevel".to_owned(), Value::from(level));
        }
    }
    if !search.contains_key("modeMask") {
        let api_only = legacy_api_only
            .as_ref()
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let api_search = legacy_api_search
            .as_ref()
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mask = if api_only {
            super::model::MODE_MASK_API
        } else if api_search {
            super::model::MODE_MASK_ALL
        } else {
            super::model::MODE_MASK_DIRECTORY | super::model::MODE_MASK_INDEX
        };
        search.insert("modeMask".to_owned(), Value::from(mask));
    }
    true
}

fn validate_source(source: &mut WorkspaceSourceDraft) -> CoreResult<()> {
    source.share_url = source_registry::normalize_source_url(&source.share_url)?;
    source.title = source.title.trim().to_owned();
    if source.title.is_empty() || source.title.chars().count() > 80 {
        return Err(CoreError::invalid("来源名称必须为 1-80 个字符"));
    }
    browse::validate_source(&LibrarySource {
        source_id: source.source_id.clone(),
        title: source.title.clone(),
        share_url: source.share_url.clone(),
        password: source.access_code.clone().unwrap_or_default(),
    })
}
fn preferences_valid(preferences: &WorkspacePreferences) -> CoreResult<()> {
    if !["system", "light", "dark"].contains(&preferences.theme_mode.as_str())
        || !["lanzou", "all", "website", "web"].contains(&preferences.home_search_default.as_str())
        || !["all", "currentSource", "currentDirectory"]
            .contains(&preferences.search_scope.as_str())
        || !(1..=1000).contains(&preferences.view_creation_rate)
    {
        return Err(CoreError::invalid("软件库偏好设置无效"));
    }
    if !preferences.download_directory.is_empty() {
        source_registry::validate_absolute_path(
            Path::new(&preferences.download_directory),
            "downloadDirectory",
        )?;
    }
    Ok(())
}
fn item_valid(item: &mut LibraryItem) -> CoreResult<()> {
    item.url = url::validate_page_url(&item.url, &url::SecurityPolicy::Production)?.to_string();
    if !item.share_url.is_empty() {
        item.share_url =
            url::validate_page_url(&item.share_url, &url::SecurityPolicy::Production)?.to_string();
    }
    Ok(())
}
fn same_item(left: &LibraryItem, right: &LibraryItem) -> bool {
    left.source_id == right.source_id && left.url == right.url && left.is_folder == right.is_folder
}

fn upsert_source(
    document: &mut WorkspaceDocument,
    mut source: WorkspaceSourceDraft,
) -> CoreResult<()> {
    source.share_url = source_registry::normalize_source_url(&source.share_url)?;
    if source.source_id.is_empty() {
        if let Some(existing) = document
            .sources
            .iter()
            .find(|existing| existing.share_url == source.share_url)
        {
            source.source_id.clone_from(&existing.source_id);
        } else {
            loop {
                source.source_id = format!("custom_{}", document.next_source);
                document.next_source += 1;
                if document
                    .sources
                    .iter()
                    .all(|existing| existing.source_id != source.source_id)
                {
                    break;
                }
            }
        }
    }
    if source.access_code.is_none() {
        source.access_code = document
            .sources
            .iter()
            .find(|existing| existing.source_id == source.source_id)
            .and_then(|existing| existing.access_code.clone());
    }
    let existing_requires_code = document
        .sources
        .iter()
        .find(|existing| existing.source_id == source.source_id)
        .is_some_and(|existing| existing.requires_code);
    if source
        .access_code
        .as_ref()
        .is_some_and(|code| !code.is_empty())
    {
        source.requires_code = false;
    } else {
        source.requires_code |= existing_requires_code;
    }
    validate_source(&mut source)?;
    if let Some(existing) = document
        .sources
        .iter_mut()
        .find(|existing| existing.source_id == source.source_id)
    {
        *existing = source;
    } else {
        if document.sources.len() >= MAX_WORKSPACE_SOURCES {
            return Err(CoreError::invalid("软件库来源不能超过 4096 个"));
        }
        document.sources.push(source);
    }
    Ok(())
}

/// The strict v2 rule document is shared with `source_registry`. Only the thin
/// wrapper is declared here; `StoredSource` and `StoredMember` are reused
/// verbatim so the on-disk format stays a single definition.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RuleDocument {
    version: u32,
    sources: Vec<source_registry::StoredSource>,
}

fn read_rule_file(path: &str) -> CoreResult<Vec<u8>> {
    let path = source_registry::validate_absolute_path(Path::new(path), "sourcePath")?;
    let metadata = fs::metadata(&path).map_err(CoreError::io)?;
    if !metadata.is_file() || metadata.len() > MAX_RULE_BYTES {
        return Err(CoreError::invalid(
            "来源规则文件不存在、不是文件或超过 512 KiB",
        ));
    }
    fs::read(&path).map_err(CoreError::io)
}

/// Applies a strict v2 rule document to the workspace, reusing the registry's
/// wire schema. Composite rules cannot be represented as a single share link,
/// so those entries are reported instead of silently mangled.
fn import_rule_document(
    document: &mut WorkspaceDocument,
    bytes: &[u8],
) -> CoreResult<(u64, u64, Vec<Value>)> {
    if bytes.len() as u64 > MAX_RULE_BYTES {
        return Err(CoreError::invalid("来源规则文件不能超过 512 KiB"));
    }
    let rules: RuleDocument =
        serde_json::from_slice(bytes).map_err(|_| CoreError::parse("仅支持严格的 v2 来源规则"))?;
    if rules.version != RULE_VERSION {
        return Err(CoreError::parse("仅支持严格的 v2 来源规则"));
    }
    if rules.sources.len() > MAX_WORKSPACE_SOURCES {
        return Err(CoreError::invalid("来源规则不能超过 4096 个来源"));
    }
    let mut known: HashSet<String> = document
        .sources
        .iter()
        .map(|source| source.share_url.clone())
        .collect();
    let mut added = 0_u64;
    let mut duplicates = 0_u64;
    let mut failures = Vec::new();
    for (index, source) in rules.sources.into_iter().enumerate() {
        let line = index + 1;
        if source.kind != 0 || !source.members.is_empty() {
            failures.push(
                json!({"line":line,"code":"unsupported_source","message":"软件库来源暂不支持合集规则"}),
            );
            continue;
        }
        let share_url = match source_registry::normalize_source_url(&source.url) {
            Ok(value) => value,
            Err(error) => {
                failures.push(json!({"line":line,"code":error.code,"message":error.message}));
                continue;
            }
        };
        if !source.id.is_empty() && source.id != share_url {
            failures.push(
                json!({"line":line,"code":"invalid_source","message":"来源身份与分享地址不一致"}),
            );
            continue;
        }
        if known.contains(&share_url) {
            duplicates += 1;
            continue;
        }
        if document.sources.len() >= MAX_WORKSPACE_SOURCES {
            failures.push(
                json!({"line":line,"code":"source_limit","message":"软件库来源不能超过 4096 个"}),
            );
            continue;
        }
        let title = if source.title.trim().is_empty() {
            share_url.clone()
        } else {
            source.title.trim().chars().take(80).collect()
        };
        let draft = WorkspaceSourceDraft {
            source_id: String::new(),
            title,
            share_url: share_url.clone(),
            access_code: if source.password.is_empty() {
                None
            } else {
                Some(source.password)
            },
            searchable: source.searchable,
            recommended: false,
            category: String::new(),
            requires_code: false,
        };
        match upsert_source(document, draft) {
            Ok(()) => {
                known.insert(share_url);
                added += 1;
            }
            Err(error) => {
                failures.push(json!({"line":line,"code":error.code,"message":error.message}));
            }
        }
    }
    Ok((added, duplicates, failures))
}

fn export_rule_document(
    document: &WorkspaceDocument,
    include_access_codes: bool,
) -> CoreResult<Vec<u8>> {
    let sources = document
        .sources
        .iter()
        .map(|source| source_registry::StoredSource {
            v: RULE_VERSION,
            id: source.share_url.clone(),
            kind: 0,
            title: source.title.clone(),
            url: source.share_url.clone(),
            password: if include_access_codes {
                source.access_code.clone().unwrap_or_default()
            } else {
                String::new()
            },
            searchable: source.searchable,
            error: String::new(),
            publisher: String::new(),
            avatar: String::new(),
            icon: String::new(),
            repository_version: String::new(),
            repository_version_mode: String::new(),
            description: String::new(),
            child_directory: false,
            origin_path: String::new(),
            origin_url: String::new(),
            parent_id: String::new(),
            overlay: false,
            metadata_override: false,
            categories: Vec::new(),
            members: Vec::new(),
        })
        .collect::<Vec<_>>();
    let mut bytes = serde_json::to_vec_pretty(&RuleDocument {
        version: RULE_VERSION,
        sources,
    })
    .map_err(|_| CoreError::new("internal_error", "来源规则序列化失败", false))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_RULE_BYTES {
        return Err(CoreError::invalid("来源规则文件不能超过 512 KiB"));
    }
    Ok(bytes)
}

pub(crate) fn selected_rule_sources(
    root: &str,
    ids: &[String],
) -> CoreResult<Vec<source_registry::StoredSource>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let (mut document, _) = read(&path(root)?)?;
    let selected = ids.iter().collect::<std::collections::HashSet<_>>();
    if selected.iter().any(|id| {
        !document
            .sources
            .iter()
            .any(|source| &source.source_id == *id)
    }) {
        return Err(CoreError::invalid("工作区来源不存在"));
    }
    document
        .sources
        .retain(|source| selected.contains(&source.source_id));
    let bytes = export_rule_document(&document, true)?;
    let rules: RuleDocument = serde_json::from_slice(&bytes)
        .map_err(|_| CoreError::new("internal_error", "来源规则反序列化失败", false))?;
    Ok(rules.sources)
}

pub(crate) fn execute(root: &str, request: WorkspaceRequest) -> CoreResult<Value> {
    let _lock = WORKSPACE_WRITES
        .lock()
        .map_err(|_| CoreError::new("workspace_busy", "软件库工作区繁忙", true))?;
    let path = path(root)?;
    let (mut document, migrated) = if path.is_file() {
        read(&path)?
    } else {
        match &request {
            WorkspaceRequest::Initialize {
                sources,
                preferences,
            } => {
                preferences_valid(preferences)?;
                let mut sources = sources.clone();
                for source in &mut sources {
                    validate_source(source)?;
                }
                (
                    WorkspaceDocument {
                        schema_version: 1,
                        generation: 0,
                        next_source: 1,
                        sources,
                        preferences: preferences.clone(),
                        favorites: Vec::new(),
                        recent: Vec::new(),
                        search_history: Vec::new(),
                    },
                    false,
                )
            }
            _ => {
                return Err(CoreError::new(
                    "workspace_uninitialized",
                    "软件库工作区尚未初始化",
                    false,
                ))
            }
        }
    };
    let mut changed = !path.is_file();
    let mut import_tally: Option<(u64, u64, Vec<Value>)> = None;
    let mut export_tally: Option<(usize, usize)> = None;
    match request {
        WorkspaceRequest::Initialize { .. } | WorkspaceRequest::Snapshot => {}
        WorkspaceRequest::SearchSources {
            query,
            source_kind,
            source_ids,
            categories,
            fuzzy_level,
        } => {
            if fuzzy_level > 3 {
                return Err(CoreError::invalid("fuzzyLevel 必须为 0-3"));
            }
            let query = super::matching::SearchQuery::new(&query);
            let labels = source_registry::normalize_categories(categories.iter());
            let name_only = query.folded.chars().count() == 1;
            let ids: Vec<_> = document
                .sources
                .iter()
                .filter(|source| {
                    let source_labels = source_registry::normalize_categories([&source.category]);
                    let text = if name_only {
                        source.title.clone()
                    } else {
                        format!("{}\n{}", source.title, source.category)
                    };
                    source_kind != super::model::SourceKind::Website
                        && (source_ids.is_empty() || source_ids.contains(&source.source_id))
                        && source_registry::categories_match(&source_labels, &labels)
                        && (query.is_empty()
                            || super::search::name_matches(&text, &query, fuzzy_level))
                })
                .map(|source| source.source_id.clone())
                .collect();
            return Ok(json!({"sourceIds": ids}));
        }
        WorkspaceRequest::SavePreferences { preferences } => {
            preferences_valid(&preferences)?;
            document.preferences = preferences;
            changed = true;
        }
        WorkspaceRequest::UpsertSource { source } => {
            upsert_source(&mut document, source)?;
            changed = true;
        }
        WorkspaceRequest::ShareSource {
            source_id,
            share_url,
        } => {
            let source = resolve_source(root, &source_id, &share_url)?;
            return Ok(
                json!({"title": source.title, "shareUrl": source.share_url, "accessCode": source.password}),
            );
        }
        WorkspaceRequest::UpsertSources { sources } => {
            for source in sources {
                upsert_source(&mut document, source)?;
            }
            changed = true;
        }
        WorkspaceRequest::ImportText { .. } => {
            return Err(CoreError::invalid("来源导入必须通过解析服务执行"))
        }
        WorkspaceRequest::ImportRulesFile { source_path } => {
            let bytes = read_rule_file(&source_path)?;
            let (added, duplicates, failures) = import_rule_document(&mut document, &bytes)?;
            changed = added > 0;
            import_tally = Some((added, duplicates, failures));
        }
        WorkspaceRequest::ImportRulesUrl { rules_url } => {
            let bytes = source_registry::fetch_rules_bytes(&rules_url)?;
            let (added, duplicates, failures) = import_rule_document(&mut document, &bytes)?;
            changed = added > 0;
            import_tally = Some((added, duplicates, failures));
        }
        WorkspaceRequest::ExportRules {
            destination_path,
            include_access_codes,
            confirmation,
        } => {
            if include_access_codes && confirmation != CREDENTIAL_EXPORT_CONFIRMATION {
                return Err(CoreError::new(
                    "credential_export_confirmation_required",
                    "导出来源访问码需要再次明确确认",
                    false,
                ));
            }
            let destination = source_registry::validate_absolute_path(
                Path::new(&destination_path),
                "destinationPath",
            )?;
            let bytes = export_rule_document(&document, include_access_codes)?;
            source_registry::atomic_write(&destination, &bytes, false)?;
            export_tally = Some((document.sources.len(), bytes.len()));
        }
        WorkspaceRequest::RemoveSources { source_ids } => {
            document
                .sources
                .retain(|source| !source_ids.contains(&source.source_id));
            changed = true;
        }
        WorkspaceRequest::Favorite { mut item, selected } => {
            item_valid(&mut item)?;
            document
                .favorites
                .retain(|existing| !same_item(existing, &item));
            if selected {
                document.favorites.insert(0, item);
            }
            changed = true;
        }
        WorkspaceRequest::RecordRecent { mut item } => {
            item_valid(&mut item)?;
            document
                .recent
                .retain(|existing| !same_item(existing, &item));
            document.recent.insert(0, item);
            document.recent.truncate(100);
            changed = true;
        }
        WorkspaceRequest::RecordSearch { query } => {
            let query = query.trim().to_owned();
            if !query.is_empty() {
                document
                    .search_history
                    .retain(|existing| existing != &query);
                document.search_history.insert(0, query);
                document.search_history.truncate(50);
                changed = true;
            }
        }
        WorkspaceRequest::ClearRecent => {
            document.recent.clear();
            changed = true;
        }
        WorkspaceRequest::ClearSearchHistory => {
            document.search_history.clear();
            changed = true;
        }
    }
    if changed {
        document.generation += 1;
        let bytes =
            serde_json::to_vec(&document).map_err(|_| CoreError::parse("软件库工作区保存失败"))?;
        source_registry::atomic_write(&path, &bytes, false)?;
    } else if migrated {
        // A one-way disk migration is not a user edit: persist the new schema
        // once without touching `generation`, so the next load is already
        // native and no legacy key survives on disk.
        let bytes =
            serde_json::to_vec(&document).map_err(|_| CoreError::parse("软件库工作区保存失败"))?;
        source_registry::atomic_write(&path, &bytes, false)?;
    }
    let records = |items: &[LibraryItem]| {
        items.iter().map(|item| json!({
        "item": item, "sourceAvailable": document.sources.iter().any(|source| source.source_id == item.source_id),
    })).collect::<Vec<_>>()
    };
    let snapshot = json!({ "generation": document.generation, "preferences": document.preferences,
        "sources": document.sources.iter().map(|source| json!({
            "sourceId": source.source_id, "title": source.title, "shareUrl": source.share_url,
            "searchable": source.searchable, "recommended": source.recommended,
            "category": source.category, "protected": source.access_code.as_ref().is_some_and(|code| !code.is_empty()),
            "requiresCode": source.requires_code,
        })).collect::<Vec<_>>(),
        "favorites": records(&document.favorites), "recent": records(&document.recent),
        "searchHistory": document.search_history,
    });
    // Rule imports keep the shared `{workspace, added, duplicates, failures}`
    // envelope so the shell renders one result shape for every import path.
    if let Some((added, duplicates, failures)) = import_tally {
        return Ok(json!({
            "workspace": snapshot, "added": added, "duplicates": duplicates, "failures": failures,
        }));
    }
    if let Some((count, bytes_written)) = export_tally {
        return Ok(json!({
            "workspace": snapshot, "count": count, "bytesWritten": bytes_written,
        }));
    }
    Ok(snapshot)
}

pub(crate) fn resolve_source(root: &str, id: &str, share_url: &str) -> CoreResult<LibrarySource> {
    let (document, _) = read(&path(root)?)?;
    let source = document
        .sources
        .iter()
        .find(|source| source.source_id == id)
        .ok_or_else(|| {
            CoreError::new(
                "source_not_found",
                "此来源已移除，可以重新添加分享链接",
                false,
            )
        })?;
    Ok(LibrarySource {
        source_id: source.source_id.clone(),
        title: source.title.clone(),
        share_url: if share_url.is_empty() {
            source.share_url.clone()
        } else {
            url::validate_page_url(share_url, &url::SecurityPolicy::Production)?.to_string()
        },
        password: source.access_code.clone().unwrap_or_default(),
    })
}

pub(crate) fn index_sources(root: &str) -> CoreResult<Vec<(LibrarySource, String)>> {
    let (document, _) = read(&path(root)?)?;
    Ok(document
        .sources
        .into_iter()
        .map(|source| {
            (
                LibrarySource {
                    source_id: source.source_id,
                    title: source.title,
                    share_url: source.share_url,
                    password: source.access_code.unwrap_or_default(),
                },
                source.category,
            )
        })
        .collect())
}

pub(crate) fn index_root(root: &str) -> CoreResult<String> {
    Ok(
        source_registry::validate_absolute_path(Path::new(root), "storageRoot")?
            .join("data")
            .join("library")
            .join("workspace-search-index")
            .to_string_lossy()
            .into_owned(),
    )
}

pub(crate) fn known_source_urls(root: &str) -> CoreResult<std::collections::HashSet<String>> {
    Ok(read(&path(root)?)?
        .0
        .sources
        .into_iter()
        .map(|source| source.share_url)
        .collect())
}

pub(crate) fn parse_import_text(
    text: &str,
    category: &str,
) -> CoreResult<(Vec<WorkspaceSourceDraft>, Vec<Value>)> {
    if text.len() > 256 * 1024 || text.lines().count() > 4096 {
        return Err(CoreError::invalid("批量导入不能超过 4096 行或 256 KiB"));
    }
    let mut sources = Vec::new();
    let mut failures = Vec::new();
    for (index, line) in text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
    {
        match source_registry::parse_plain_source_line(line.trim(), category) {
            Ok(source) => sources.push(WorkspaceSourceDraft {
                source_id: String::new(),
                title: String::new(),
                share_url: source.url,
                access_code: Some(source.password),
                searchable: source.searchable,
                recommended: false,
                category: category.to_owned(),
                requires_code: false,
            }),
            Err(error) => {
                failures.push(json!({"line":index+1,"code":error.code,"message":error.message}))
            }
        }
    }
    Ok((sources, failures))
}

pub(crate) fn probe_source(root: &str, source: &WorkspaceSourceDraft) -> CoreResult<LibrarySource> {
    let code = if let Some(code) = &source.access_code {
        code.clone()
    } else if source.source_id.is_empty() {
        String::new()
    } else {
        resolve_source(root, &source.source_id, &source.share_url)?.password
    };
    Ok(LibrarySource {
        source_id: if source.source_id.is_empty() {
            "workspace_probe".into()
        } else {
            source.source_id.clone()
        },
        title: source.title.clone(),
        share_url: source_registry::normalize_source_url(&source.share_url)?,
        password: code,
    })
}

pub(crate) fn attach_source_codes(root: &str, mut command: Command) -> CoreResult<Command> {
    match &mut command {
        Command::LibraryBrowse {
            source_id,
            share_url,
            password,
            ..
        }
        | Command::LibraryMetadata {
            source_id,
            share_url,
            password,
        }
        | Command::LibraryResolve {
            source_id,
            share_url,
            password,
        }
        | Command::LibraryDescribe {
            source_id,
            share_url,
            password,
        }
        | Command::LibraryDownload {
            source_id,
            share_url,
            password,
            ..
        } => {
            *password = resolve_source(root, source_id, share_url)?.password;
        }
        Command::LibrarySearch {
            sources, options, ..
        }
        | Command::LibrarySearchStart {
            sources, options, ..
        } => {
            for source in sources {
                *source = resolve_source(root, &source.source_id, &source.share_url)?;
            }
            options.index_storage_root = index_root(root)?;
        }
        Command::LibraryCollect { sources, .. } => {
            for source in sources {
                *source = resolve_source(root, &source.source_id, &source.share_url)?;
            }
        }
        _ => return Err(CoreError::invalid("此操作不属于软件库来源工作区")),
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_workspace_view_creation_rate_default_is_1000() {
        assert_eq!(WorkspacePreferences::default().view_creation_rate, 1000);
    }

    #[test]
    fn test_workspace_view_creation_rate_accepts_1000_and_preserves_100() {
        let mut preferences = WorkspacePreferences {
            view_creation_rate: 1000,
            ..WorkspacePreferences::default()
        };
        assert!(preferences_valid(&preferences).is_ok());
        preferences.view_creation_rate = 100;
        assert!(preferences_valid(&preferences).is_ok());
        preferences.view_creation_rate = 1001;
        assert!(preferences_valid(&preferences).is_err());
    }

    fn embedded() -> Vec<WorkspaceSourceDraft> {
        vec![WorkspaceSourceDraft {
            source_id: "embedded".into(),
            title: "Tools".into(),
            share_url: "https://www.lanzoux.com/btools".into(),
            access_code: Some("fixture-access-code".into()),
            searchable: true,
            recommended: true,
            category: "Tools".into(),
            requires_code: false,
        }]
    }

    #[test]
    fn test_workspace_requires_code_survives_snapshot_and_clears_with_access_code() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let snapshot = execute(
            root,
            WorkspaceRequest::Initialize {
                sources: vec![WorkspaceSourceDraft {
                    source_id: "locked".into(),
                    title: "Locked directory".into(),
                    share_url: "https://www.lanzoux.com/blocked".into(),
                    access_code: None,
                    searchable: true,
                    recommended: false,
                    category: String::new(),
                    requires_code: true,
                }],
                preferences: WorkspacePreferences::default(),
            },
        )
        .unwrap();
        assert_eq!(snapshot["sources"][0]["requiresCode"], true);
        assert_eq!(snapshot["sources"][0]["protected"], false);

        let snapshot = execute(
            root,
            WorkspaceRequest::UpsertSource {
                source: WorkspaceSourceDraft {
                    source_id: "locked".into(),
                    title: "Locked directory".into(),
                    share_url: "https://www.lanzoux.com/blocked".into(),
                    access_code: Some("resolved-code".into()),
                    searchable: true,
                    recommended: false,
                    category: String::new(),
                    requires_code: false,
                },
            },
        )
        .unwrap();
        assert_eq!(snapshot["sources"][0]["requiresCode"], false);
        assert_eq!(snapshot["sources"][0]["protected"], true);
        assert!(!snapshot.to_string().contains("resolved-code"));
    }

    #[test]
    fn test_workspace_search_sources_uses_scope_category_and_fuzzy_matching() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let mut sources = embedded();
        sources[0].title = "Rust Tool".into();
        sources.push(WorkspaceSourceDraft {
            source_id: "other".into(),
            title: "Rust Notes".into(),
            share_url: "https://www.lanzoux.com/bnotes".into(),
            access_code: Some("private-code".into()),
            searchable: true,
            recommended: false,
            category: "Books".into(),
            requires_code: false,
        });
        execute(
            root,
            WorkspaceRequest::Initialize {
                sources,
                preferences: WorkspacePreferences::default(),
            },
        )
        .unwrap();
        let request: WorkspaceRequest = serde_json::from_value(json!({
            "action":"search_sources", "query":"rs", "sourceIds":["embedded"],
            "categories":["Tools", "Books"], "fuzzyLevel":1
        }))
        .unwrap();
        let result = execute(root, request).unwrap();
        assert_eq!(result["sourceIds"], json!(["embedded"]));
        assert!(!result.to_string().contains("private-code"));
    }

    #[test]
    fn test_workspace_search_injects_index_root_before_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        execute(
            root,
            WorkspaceRequest::Initialize {
                sources: embedded(),
                preferences: WorkspacePreferences::default(),
            },
        )
        .unwrap();
        let command: Command = serde_json::from_value(json!({
            "op":"library_search_start", "operationId":"workspace-index-test",
            "query":"tool", "sources":[{"sourceId":"embedded", "title":"Tools",
              "shareUrl":"https://www.lanzoux.com/btools"}], "options":{"indexStorageRoot":"caller-controlled"}
        }))
        .unwrap();
        match attach_source_codes(root, command).unwrap() {
            Command::LibrarySearchStart { options, .. } => {
                assert_eq!(options.index_storage_root, index_root(root).unwrap())
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn test_workspace_initializes_once_and_reloads_without_exposing_access_codes() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        execute(
            root,
            WorkspaceRequest::Initialize {
                sources: embedded(),
                preferences: WorkspacePreferences::default(),
            },
        )
        .unwrap();
        execute(
            root,
            WorkspaceRequest::SavePreferences {
                preferences: WorkspacePreferences {
                    theme_mode: "dark".into(),
                    search_scope: "currentSource".into(),
                    ..Default::default()
                },
            },
        )
        .unwrap();
        let snapshot = execute(
            root,
            WorkspaceRequest::Initialize {
                sources: Vec::new(),
                preferences: WorkspacePreferences::default(),
            },
        )
        .unwrap();
        assert_eq!(snapshot["sources"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["preferences"]["themeMode"], "dark");
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(!json.contains("fixture-access-code"));
        assert!(!json.contains("password"));
        assert!(!json.contains("accessCode"));
        let source = resolve_source(root, "embedded", "https://www.lanzoux.com/ichild").unwrap();
        assert_eq!(source.password, "fixture-access-code");
    }

    #[test]
    fn test_workspace_keeps_favorites_after_source_removal_and_records_history() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        execute(
            root,
            WorkspaceRequest::Initialize {
                sources: embedded(),
                preferences: WorkspacePreferences::default(),
            },
        )
        .unwrap();
        let item = super::LibraryItem {
            source_id: "embedded".into(),
            title: "Tool.apk".into(),
            url: "https://www.lanzoux.com/itool".into(),
            share_url: "https://www.lanzoux.com/itool".into(),
            ..Default::default()
        };
        execute(
            root,
            WorkspaceRequest::Favorite {
                item: item.clone(),
                selected: true,
            },
        )
        .unwrap();
        execute(root, WorkspaceRequest::RecordRecent { item }).unwrap();
        execute(
            root,
            WorkspaceRequest::RecordSearch {
                query: "tool".into(),
            },
        )
        .unwrap();
        let snapshot = execute(
            root,
            WorkspaceRequest::RemoveSources {
                source_ids: vec!["embedded".into()],
            },
        )
        .unwrap();
        assert_eq!(snapshot["favorites"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["favorites"][0]["sourceAvailable"], false);
        assert_eq!(snapshot["recent"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["searchHistory"][0], "tool");
        assert!(resolve_source(root, "embedded", "https://www.lanzoux.com/itool").is_err());
    }

    #[test]
    fn test_legacy_search_preferences_migrate_once_to_disk() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let file = path(root).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"schemaVersion":1,"generation":7,"nextSource":2,
                "preferences":{"themeMode":"dark","searchScope":"all",
                  "search":{"untilLastPage":true,"maxPages":0,"recursiveFolders":false,
                    "fuzzy":true,"apiOnly":false,"apiSearch":false},
                  "viewCreationRate":100,"gridView":true,"showDescription":true,"downloadDirectory":""},
                "sources":[],"favorites":[],"recent":[],"searchHistory":[]}"#,
        )
        .unwrap();

        // First snapshot migrates in memory and rewrites the disk schema.
        let snapshot = execute(root, WorkspaceRequest::Snapshot).unwrap();
        assert_eq!(snapshot["preferences"]["search"]["fuzzyLevel"], 3);
        assert_eq!(snapshot["preferences"]["search"]["modeMask"], 6);
        assert_eq!(snapshot["generation"], 7, "migration is not a user edit");

        let migrated = std::fs::read_to_string(&file).unwrap();
        assert!(!migrated.contains("\"fuzzy\""), "{migrated}");
        assert!(!migrated.contains("apiOnly"), "{migrated}");
        assert!(!migrated.contains("apiSearch"), "{migrated}");
        assert!(migrated.contains("fuzzyLevel"), "{migrated}");
        assert!(migrated.contains("modeMask"), "{migrated}");

        // Second load is already native; nothing else changes.
        let again = execute(root, WorkspaceRequest::Snapshot).unwrap();
        assert_eq!(again["preferences"]["search"]["fuzzyLevel"], 3);
        assert_eq!(again["generation"], 7);
    }

    #[test]
    fn test_legacy_api_only_and_api_search_map_to_masks() {
        let cases = [
            (r#""apiOnly":true,"apiSearch":false"#, 1_u8),
            (r#""apiOnly":false,"apiSearch":true"#, 7_u8),
            (r#""apiOnly":false,"apiSearch":false"#, 6_u8),
        ];
        for (legacy, expected) in cases {
            let mut value: Value = serde_json::from_str(&format!(
                r#"{{"preferences":{{"search":{{"fuzzy":false,{legacy}}}}}}}"#
            ))
            .unwrap();
            assert!(migrate_legacy_search_preferences(&mut value));
            assert_eq!(
                value["preferences"]["search"]["modeMask"], expected,
                "{legacy}"
            );
        }
        let mut empty: Value = serde_json::from_str(r#"{"preferences":{"search":{}}}"#).unwrap();
        assert!(!migrate_legacy_search_preferences(&mut empty));
    }

    #[test]
    fn test_workspace_rejects_untrusted_sources_without_overwriting_current_data() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        execute(
            root,
            WorkspaceRequest::Initialize {
                sources: embedded(),
                preferences: WorkspacePreferences::default(),
            },
        )
        .unwrap();
        let mut invalid = embedded().remove(0);
        invalid.source_id.clear();
        invalid.share_url = "https://lanzoux.com.evil.test/b1".into();
        assert!(execute(root, WorkspaceRequest::UpsertSource { source: invalid }).is_err());
        let snapshot = execute(root, WorkspaceRequest::Snapshot).unwrap();
        assert_eq!(snapshot["sources"].as_array().unwrap().len(), 1);
        assert!(execute("relative", WorkspaceRequest::Snapshot).is_err());
    }
}
#[test]
fn test_workspace_recipe_theme_is_only_used_for_first_initialization() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let request = |mode| {
        serde_json::from_value(serde_json::json!({
            "action": "initialize", "sources": [],
            "preferences": { "themeMode": mode }
        }))
        .unwrap()
    };
    assert_eq!(
        execute(root, request("dark")).unwrap()["preferences"]["themeMode"],
        "dark"
    );
    assert_eq!(
        execute(root, request("light")).unwrap()["preferences"]["themeMode"],
        "dark"
    );
}

#[test]
fn test_workspace_code_is_only_returned_by_an_explicit_share_request() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let initialized = execute(
        root,
        serde_json::from_value(serde_json::json!({
            "action": "initialize", "preferences": {},
            "sources": [{ "sourceId": "protected", "title": "Protected source",
                "shareUrl": "https://www.lanzouw.com/bsource", "accessCode": "fixture-access" }]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(!initialized.to_string().contains("fixture-access"));
    let shared = execute(root, serde_json::from_value(serde_json::json!({
            "action": "share_source", "sourceId": "protected", "shareUrl": "https://www.lanzouw.com/ifile"
        })).unwrap()).unwrap();
    assert_eq!(shared["accessCode"], "fixture-access");
    assert_eq!(shared["shareUrl"], "https://www.lanzouw.com/ifile");
    let snapshot = execute(root, WorkspaceRequest::Snapshot).unwrap();
    assert!(!snapshot.to_string().contains("fixture-access"));
    assert!(!snapshot.to_string().contains("accessCode"));
}

#[test]
fn test_workspace_import_reuses_link_parser_and_keeps_invalid_lines_separate() {
    let (sources, failures) = parse_import_text(
        "https://www.lanzoux.com/bone fixture-code\nhttps://www.lanzoui.com/btwo\nhttps://lanzoux.com.evil.test/bbad", "Tools"
    ).unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].access_code.as_deref(), Some("fixture-code"));
    assert_eq!(sources[1].category, "Tools");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["line"], 3);
    assert!(!serde_json::to_string(&failures)
        .unwrap()
        .contains("fixture-code"));
}
