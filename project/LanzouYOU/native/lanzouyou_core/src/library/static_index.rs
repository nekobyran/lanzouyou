//! User supplied static search indexes.
//!
//! A static index is a pre-built `search-index-v1` entry list shipped by the
//! user (plain JSON or gzip). It is imported once, registered under
//! `<storageRoot>/data/library/static-index`, and answers later keywords
//! without any network work. This mirrors the Plus `StaticIndexStore`
//! semantics: one selected candidate, an explicit enable switch, and entries
//! that reuse the directory index item shape.
//!
//! Credentials are never copied out of an entry. Only presentation fields are
//! read, so an exported index cannot leak an access code through a listing or
//! a search result.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use flate2::read::GzDecoder;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::{CoreError, CoreResult};

use super::{
    matching::{self, SearchQuery},
    model::{LibraryItem, LibrarySource},
    search::search_item_key,
    source_registry,
    url::SecurityPolicy,
};

const SCHEMA_VERSION: u32 = 1;
const REGISTRY_FILE: &str = "registry.json";
const MAX_IMPORT_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_NAME: &str = "静态索引";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StaticIndexInfo {
    id: String,
    name: String,
    built_at: u64,
    entry_count: u32,
    source_count: u32,
    covered_source_count: u32,
    size_bytes: u64,
    raw_bytes: u64,
}

impl StaticIndexInfo {
    fn value(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "builtAt": self.built_at,
            "entryCount": self.entry_count,
            "sourceCount": self.source_count,
            "coveredSourceCount": self.covered_source_count,
            "sizeBytes": self.size_bytes,
            "rawBytes": self.raw_bytes,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Registry {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    selected_id: String,
    #[serde(default)]
    indexes: Vec<StaticIndexInfo>,
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            enabled: false,
            selected_id: String::new(),
            indexes: Vec::new(),
        }
    }
}

struct Layout {
    dir: PathBuf,
}

impl Layout {
    fn open(storage_root: &str) -> CoreResult<Self> {
        if storage_root.trim().is_empty() {
            return Err(CoreError::invalid("静态索引存储根目录为空"));
        }
        let base = source_registry::validate_absolute_path(
            Path::new(storage_root.trim()),
            "storageRoot",
        )?;
        fs::create_dir_all(&base).map_err(CoreError::io)?;
        let base = fs::canonicalize(&base).map_err(CoreError::io)?;
        let dir = base.join("data").join("library").join("static-index");
        fs::create_dir_all(&dir).map_err(CoreError::io)?;
        Ok(Self { dir })
    }

    fn registry_path(&self) -> PathBuf {
        self.dir.join(REGISTRY_FILE)
    }

    fn index_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}.json", safe_id(id)))
    }
}

/// Short per-root write locks. Only local registry read-modify-write happens
/// inside; parsing and matching stay outside so a large import does not block
/// another library operation for longer than its own registry commit.
static DIR_LOCKS: Lazy<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn dir_lock(dir: &Path) -> Arc<Mutex<()>> {
    let mut locks = DIR_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry(dir.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

struct CachedIndex {
    revision: (u64, u64),
    items: Arc<Vec<LibraryItem>>,
}

/// Parsed entry lists keyed by index file. Import/delete invalidate the entry;
/// a warm search reuses it while the file revision is unchanged.
static INDEX_CACHE: Lazy<Mutex<HashMap<PathBuf, CachedIndex>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn modified_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn load_registry(layout: &Layout) -> CoreResult<Registry> {
    let path = layout.registry_path();
    if !path.is_file() {
        return Ok(Registry::default());
    }
    let bytes = fs::read(&path).map_err(CoreError::io)?;
    if bytes.is_empty() {
        return Ok(Registry::default());
    }
    serde_json::from_slice::<Registry>(&bytes)
        .map_err(|_| CoreError::parse("静态索引注册表格式错误"))
}

fn save_registry(layout: &Layout, registry: &Registry) -> CoreResult<()> {
    let bytes = serde_json::to_vec(registry)
        .map_err(|_| CoreError::parse("静态索引注册表序列化失败"))?;
    source_registry::atomic_write(&layout.registry_path(), &bytes, false)
}

fn valid_indexes<'a>(layout: &Layout, registry: &'a Registry) -> Vec<&'a StaticIndexInfo> {
    registry
        .indexes
        .iter()
        .filter(|info| layout.index_path(&info.id).is_file())
        .collect()
}

fn snapshot(layout: &Layout, registry: &Registry) -> Value {
    let indexes = valid_indexes(layout, registry);
    let selected = registry.selected_id.trim();
    let selected_id = indexes
        .iter()
        .find(|info| info.id == selected)
        .map(|info| info.id.clone())
        .unwrap_or_default();
    json!({
        "enabled": registry.enabled,
        "selectedId": selected_id,
        "indexes": indexes.iter().map(|info| info.value()).collect::<Vec<_>>(),
    })
}

fn safe_id(value: &str) -> String {
    let filtered = value
        .trim()
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .collect::<String>();
    if filtered.is_empty() {
        "index".to_owned()
    } else {
        filtered
    }
}

fn new_id(layout: &Layout, registry: &Registry) -> String {
    let base = format!("si-{}", now_ms());
    let mut id = base.clone();
    let mut suffix = 1_u32;
    while layout.index_path(&id).exists() || registry.indexes.iter().any(|info| info.id == id) {
        id = format!("{base}-{suffix}");
        suffix = suffix.saturating_add(1);
    }
    id
}

fn is_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

fn inflate(bytes: &[u8]) -> CoreResult<Vec<u8>> {
    let mut output = Vec::new();
    GzDecoder::new(bytes)
        .take(MAX_IMPORT_BYTES + 1)
        .read_to_end(&mut output)
        .map_err(|_| CoreError::parse("静态索引 gzip 解压失败"))?;
    if output.len() as u64 > MAX_IMPORT_BYTES {
        return Err(CoreError::invalid("静态索引解压后过大（上限 256 MB）"));
    }
    Ok(output)
}

fn read_path(path: &str) -> CoreResult<Vec<u8>> {
    let path = source_registry::validate_absolute_path(Path::new(path.trim()), "indexPath")?;
    let metadata = fs::metadata(&path).map_err(CoreError::io)?;
    if !metadata.is_file() {
        return Err(CoreError::invalid("静态索引文件不存在"));
    }
    if metadata.len() > MAX_IMPORT_BYTES {
        return Err(CoreError::invalid("静态索引文件过大（上限 256 MB）"));
    }
    fs::read(&path).map_err(CoreError::io)
}

fn read_bytes(encoded: &str) -> CoreResult<Vec<u8>> {
    let bytes = STANDARD
        .decode(encoded.trim())
        .map_err(|_| CoreError::invalid("静态索引字节不是有效的 Base64"))?;
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err(CoreError::invalid("静态索引文件过大（上限 256 MB）"));
    }
    Ok(bytes)
}

struct ParsedIndex {
    title: String,
    built_at: Option<u64>,
    source_count: Option<u32>,
    covered_source_count: Option<u32>,
    items: Vec<LibraryItem>,
}

fn text_field(map: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(value) = map.get(*key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    String::new()
}

fn u64_field(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|number| number.max(0.0) as u64))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn parse_entry(value: &Value) -> Option<LibraryItem> {
    let map = value.as_object()?;
    let title = text_field(map, &["title"]);
    let url = text_field(map, &["url"]);
    let share = text_field(map, &["shareUrl", "share"]);
    if url.is_empty() && share.is_empty() {
        return None;
    }
    let mut item = LibraryItem {
        source_id: text_field(map, &["sourceId"]),
        title,
        url: if url.is_empty() { share.clone() } else { url },
        share_url: if share.is_empty() {
            String::new()
        } else {
            share
        },
        size: text_field(map, &["size"]),
        time: text_field(map, &["time"]),
        icon_url: text_field(map, &["iconUrl", "icon"]),
        source: text_field(map, &["source"]),
        description: text_field(map, &["description"]),
        folder_id: text_field(map, &["folderId"]),
        is_folder: map
            .get("isFolder")
            .and_then(Value::as_bool)
            .or_else(|| map.get("folder").and_then(Value::as_bool))
            .unwrap_or(false),
        ..LibraryItem::default()
    };
    if item.share_url.is_empty() {
        item.share_url = item.url.clone();
    }
    Some(item)
}

fn parse_index(bytes: &[u8]) -> CoreResult<ParsedIndex> {
    let value = serde_json::from_slice::<Value>(bytes)
        .map_err(|_| CoreError::parse("静态索引不是有效 JSON"))?;
    let (meta, entries) = match value {
        Value::Array(entries) => (Map::new(), entries),
        Value::Object(mut object) => {
            let entries = object.remove("entries").or_else(|| object.remove("items"));
            match entries {
                Some(Value::Array(entries)) => (object, entries),
                _ => return Err(CoreError::parse("静态索引缺少 entries 数组")),
            }
        }
        _ => return Err(CoreError::parse("静态索引格式错误")),
    };
    let items = entries
        .iter()
        .filter_map(parse_entry)
        .collect::<Vec<LibraryItem>>();
    let title = meta
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    let built_at = u64_field(meta.get("builtAt")).filter(|value| *value > 0);
    let source_count = u64_field(meta.get("sourceCount"))
        .map(|value| value.min(u64::from(u32::MAX)) as u32)
        .filter(|value| *value > 0);
    let covered_source_count = meta
        .get("coverage")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| u64_field(row.get("entryCount")).unwrap_or(0) > 0)
                .count()
                .min(u32::MAX as usize) as u32
        });
    Ok(ParsedIndex {
        title,
        built_at,
        source_count,
        covered_source_count,
        items,
    })
}

fn distinct_sources(items: &[LibraryItem]) -> u32 {
    let mut seen = HashSet::new();
    for item in items {
        let source = if item.source_id.trim().is_empty() {
            item.source.trim()
        } else {
            item.source_id.trim()
        };
        if !source.is_empty() {
            seen.insert(source.to_lowercase());
        }
    }
    seen.len().min(u32::MAX as usize) as u32
}

fn fallback_name(name: &str, path: &str) -> String {
    let provided = name.trim();
    let mut value = if provided.is_empty() {
        Path::new(path.trim())
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .trim()
            .to_owned()
    } else {
        provided.to_owned()
    };
    if !value.is_empty() {
        for suffix in [".json", ".lzindex", ".gz"] {
            if value.to_lowercase().ends_with(suffix) {
                value.truncate(value.len() - suffix.len());
            }
        }
    }
    if value.is_empty() {
        DEFAULT_NAME.to_owned()
    } else {
        value
    }
}

fn stored_document(parsed: &ParsedIndex, name: &str, built_at: u64) -> CoreResult<(Vec<u8>, u32, u32)> {
    let items = &parsed.items;
    let sources = parsed.source_count.unwrap_or_else(|| distinct_sources(items));
    let distinct = distinct_sources(items);
    let covered = parsed
        .covered_source_count
        .unwrap_or(distinct)
        .min(sources.max(distinct));
    let document = json!({
        "schemaVersion": SCHEMA_VERSION,
        "title": name,
        "builtAt": built_at,
        "sourceCount": sources,
        "coveredSourceCount": covered,
        "entries": items,
    });
    let bytes = serde_json::to_vec(&document)
        .map_err(|_| CoreError::parse("静态索引序列化失败"))?;
    Ok((bytes, sources, covered))
}

pub(crate) fn import(
    storage_root: &str,
    path: &str,
    bytes_base64: &str,
    name: &str,
) -> CoreResult<Value> {
    if path.trim().is_empty() && bytes_base64.trim().is_empty() {
        return Err(CoreError::invalid("静态索引文件为空"));
    }
    let layout = Layout::open(storage_root)?;
    let raw = if !path.trim().is_empty() {
        read_path(path)?
    } else {
        read_bytes(bytes_base64)?
    };
    if raw.is_empty() {
        return Err(CoreError::invalid("静态索引文件为空"));
    }
    let size_bytes = raw.len() as u64;
    let plain = if is_gzip(&raw) { inflate(&raw)? } else { raw };
    let parsed = parse_index(&plain)?;
    if parsed.items.is_empty() {
        return Err(CoreError::invalid("静态索引条目为空"));
    }
    let lock = dir_lock(&layout.dir);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut registry = load_registry(&layout)?;
    let id = new_id(&layout, &registry);
    let built_at = parsed.built_at.unwrap_or_else(now_ms);
    let index_name = if parsed.title.trim().is_empty() {
        fallback_name(name, path)
    } else {
        parsed.title.clone()
    };
    let (stored, source_count, covered_source_count) =
        stored_document(&parsed, &index_name, built_at)?;
    let target = layout.index_path(&id);
    source_registry::atomic_write(&target, &stored, false)?;
    let info = StaticIndexInfo {
        id,
        name: index_name,
        built_at,
        entry_count: parsed.items.len().min(u32::MAX as usize) as u32,
        source_count,
        covered_source_count,
        size_bytes,
        raw_bytes: stored.len() as u64,
    };
    registry.indexes.push(info.clone());
    save_registry(&layout, &registry)?;
    INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&target);
    let mut value = snapshot(&layout, &registry);
    if let Value::Object(map) = &mut value {
        map.insert("imported".to_owned(), info.value());
    }
    Ok(value)
}

pub(crate) fn list(storage_root: &str) -> CoreResult<Value> {
    let layout = Layout::open(storage_root)?;
    let registry = load_registry(&layout)?;
    Ok(snapshot(&layout, &registry))
}

pub(crate) fn select(storage_root: &str, id: &str) -> CoreResult<Value> {
    let layout = Layout::open(storage_root)?;
    let requested = id.trim();
    let lock = dir_lock(&layout.dir);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut registry = load_registry(&layout)?;
    if !requested.is_empty() {
        let known = registry
            .indexes
            .iter()
            .any(|info| info.id == requested && layout.index_path(&info.id).is_file());
        if !known {
            return Err(CoreError::new(
                "static_index_not_found",
                "未找到可用的静态索引",
                false,
            ));
        }
    }
    registry.selected_id = requested.to_owned();
    save_registry(&layout, &registry)?;
    Ok(snapshot(&layout, &registry))
}

pub(crate) fn delete(storage_root: &str, id: &str) -> CoreResult<Value> {
    let layout = Layout::open(storage_root)?;
    let requested = id.trim().to_owned();
    if requested.is_empty() {
        return Err(CoreError::invalid("静态索引 id 为空"));
    }
    let lock = dir_lock(&layout.dir);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut registry = load_registry(&layout)?;
    let target = layout.index_path(&requested);
    if target.is_file() {
        fs::remove_file(&target).map_err(CoreError::io)?;
    }
    registry.indexes.retain(|info| info.id != requested);
    if registry.selected_id == requested {
        registry.selected_id.clear();
    }
    save_registry(&layout, &registry)?;
    INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&target);
    Ok(snapshot(&layout, &registry))
}

pub(crate) fn set_enabled(storage_root: &str, enabled: bool) -> CoreResult<Value> {
    let layout = Layout::open(storage_root)?;
    let lock = dir_lock(&layout.dir);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut registry = load_registry(&layout)?;
    registry.enabled = enabled;
    save_registry(&layout, &registry)?;
    Ok(snapshot(&layout, &registry))
}

fn load_items(layout: &Layout, id: &str) -> CoreResult<Arc<Vec<LibraryItem>>> {
    let path = layout.index_path(id);
    let metadata = fs::metadata(&path).map_err(CoreError::io)?;
    let revision = (metadata.len(), modified_ms(&path));
    if let Some(cached) = INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&path)
    {
        if cached.revision == revision {
            return Ok(cached.items.clone());
        }
    }
    let bytes = fs::read(&path).map_err(CoreError::io)?;
    let parsed = parse_index(&bytes)?;
    let items = Arc::new(parsed.items);
    INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            path,
            CachedIndex {
                revision,
                items: items.clone(),
            },
        );
    Ok(items)
}

fn resolve_source_id<'a>(item: &LibraryItem, sources: &'a [LibrarySource]) -> Option<&'a str> {
    let id = item.source_id.trim();
    if !id.is_empty() {
        if let Some(source) = sources.iter().find(|source| source.source_id == id) {
            return Some(source.source_id.as_str());
        }
    }
    let title = item.source.trim();
    if title.is_empty() {
        return None;
    }
    sources
        .iter()
        .find(|source| source.title.trim().eq_ignore_ascii_case(title))
        .map(|source| source.source_id.as_str())
}

fn rank_field(value: &str, query: &SearchQuery, level: u8) -> i32 {
    let folded = value.to_lowercase().replace('\\', "/");
    matching::match_rank_folded(&folded, query, level)
}

fn entry_rank(item: &LibraryItem, query: &SearchQuery, level: u8) -> i32 {
    let title = rank_field(&item.title, query, level);
    if title >= 0 {
        return title;
    }
    let description = rank_field(&item.description, query, level);
    if description >= 0 {
        return 1000 + description;
    }
    let source = rank_field(&item.source, query, level);
    if source < 0 {
        -1
    } else {
        3000 + source
    }
}

/// Matches the selected static index against one search request.
///
/// Only enabled + explicitly selected indexes participate. Rows are filtered
/// to the requested sources by id, then by source title, so an imported index
/// never injects results from a source the caller did not select. Duplicate
/// URLs keep the best rank and the original file order breaks ties, which
/// keeps the merged page deterministic.
pub(crate) fn search_selected(
    storage_root: &str,
    query: &str,
    level: u8,
    sources: &[LibrarySource],
    policy: &SecurityPolicy,
) -> Vec<LibraryItem> {
    if storage_root.trim().is_empty() || sources.is_empty() {
        return Vec::new();
    }
    let Ok(layout) = Layout::open(storage_root) else {
        return Vec::new();
    };
    let Ok(registry) = load_registry(&layout) else {
        return Vec::new();
    };
    if !registry.enabled || registry.selected_id.trim().is_empty() {
        return Vec::new();
    }
    let selected = registry.selected_id.trim();
    let Some(info) = registry
        .indexes
        .iter()
        .find(|info| info.id == selected && layout.index_path(&info.id).is_file())
    else {
        return Vec::new();
    };
    let Ok(items) = load_items(&layout, &info.id) else {
        return Vec::new();
    };
    let prepared = matching::SearchQuery::new(&query.replace('\\', "/"));
    let mut rows: Vec<(i32, usize, LibraryItem)> = Vec::new();
    let mut positions = HashMap::<String, usize>::new();
    for (position, item) in items.iter().enumerate() {
        let Some(source_id) = resolve_source_id(item, sources) else {
            continue;
        };
        let rank = entry_rank(item, &prepared, level);
        if rank < 0 {
            continue;
        }
        let mut matched = item.clone();
        matched.source_id = source_id.to_owned();
        matched.indexed = true;
        matched.rank = rank;
        matched.depth = 0;
        let key = search_item_key(&matched, policy);
        if let Some(index) = positions.get(&key).copied() {
            if rank < rows[index].0 {
                rows[index] = (rank, position, matched);
            }
        } else {
            positions.insert(key, rows.len());
            rows.push((rank, position, matched));
        }
    }
    rows.sort_by_key(|(rank, position, _)| (*rank, *position));
    rows.into_iter().map(|(_, _, item)| item).collect()
}

#[cfg(test)]
#[path = "static_index_tests.rs"]
mod tests;
