//! Persistent, network-free search index for public library sources.
//!
//! The index records raw directory listings from complete and in-progress walks,
//! then answers later keyword queries locally. It is keyed
//! by source identity plus the traversal scope, so a recursive walk and a
//! single folder never share a slot.
//!
//! Design constraints from the project rules:
//! - No hashing: identity is a normalized URL plus a monotonic slot id.
//! - Ordinary bounded searches never publish a complete slot.
//! - A child-folder failure must not overwrite an existing complete slot.
//! - Cache read/write happens under a short process-local critical section;
//!   network work stays outside every lock.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

use crate::{
    error::{CoreError, CoreResult},
    operation::OperationHandle,
};

use super::{
    matching::{match_rank_folded, SearchQuery},
    model::{LibraryItem, LibrarySource, DEFAULT_INDEX_RETENTION_DAYS},
    url::{normalize_public_share_url, parse_folder_target, validate_page_url, SecurityPolicy},
};

/// Plus `indexedItemMatchRank`: the first matching field decides the rank band
/// (title, then description +1000, real path +2000, source +3000), never the
/// minimum across fields. Index matching uses `foldDirectorySearch` (Locale.ROOT
/// lowercase plus `\` → `/`) on both the four fields and the query, so a Windows
/// style query matches a real `/`-joined path.
fn indexed_item_match_rank(entry: &IndexEntry, query: &SearchQuery, level: u8) -> i32 {
    let title = match_rank_folded(&fold_index_text(&entry.item.title), query, level);
    if title >= 0 {
        return title;
    }
    let description = match_rank_folded(&fold_index_text(&entry.item.description), query, level);
    if description >= 0 {
        return 1000 + description;
    }
    let path = match_rank_folded(&fold_index_text(&entry.path), query, level);
    if path >= 0 {
        return 2000 + path;
    }
    let source = match_rank_folded(&fold_index_text(&entry.item.source), query, level);
    if source < 0 {
        -1
    } else {
        3000 + source
    }
}

/// `foldDirectorySearch`: lowercase, then treat `\` as `/`.
fn fold_index_text(value: &str) -> String {
    value.to_lowercase().replace('\\', "/")
}

/// Build the index query with the same slash folding applied to the needle.
/// Returns `None` for an empty query so callers can skip the scan.
pub(crate) fn index_query(query: &str) -> SearchQuery {
    SearchQuery::new(&query.replace('\\', "/"))
}

const MANIFEST_FILE: &str = "search-index-manifest.json";
const SLOTS_DIR: &str = "slots";
/// Bumped when the slot file gained real `path`/`depth` entry fields. Older
/// slots fail the version check and are treated as a miss, so a rebuild
/// happens naturally instead of serving an entry without real traversal data.
const SCHEMA_VERSION: u32 = 2;
const MAX_SLOT_ITEMS: usize = 50_000;
const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

/// Short per-root write locks. Only local manifest read-modify-write happens
/// inside; network work never takes these locks.
static INDEX_LOCKS: Lazy<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn root_lock(root: &Path) -> Arc<Mutex<()>> {
    let mut locks = INDEX_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry(root.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IndexManifest {
    schema_version: u32,
    #[serde(default)]
    next_slot_id: u64,
    #[serde(default)]
    slots: Vec<IndexSlot>,
}

impl Default for IndexManifest {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            next_slot_id: 1,
            slots: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IndexSlot {
    slot_id: u64,
    source_id: String,
    scope_key: String,
    recursive: bool,
    /// A partial slot is searchable but cannot replace a complete walk.
    #[serde(default)]
    complete: bool,
    scanned_at_ms: u64,
    title: String,
    item_count: usize,
}

/// One persisted index row. Identity and match fields are stored explicitly
/// and the real traversal `path`/`depth` travel with the item, so a warm hit
/// can rank exactly like a fresh walk and never invents a path from a URL.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct IndexEntry {
    pub(crate) item: LibraryItem,
    pub(crate) path: String,
    pub(crate) depth: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IndexSlotFile {
    schema_version: u32,
    slot_id: u64,
    #[serde(default)]
    entries: Vec<IndexEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchIndexSnapshot {
    pub(crate) items: Vec<LibraryItem>,
    pub(crate) title: String,
    pub(crate) complete: bool,
}

pub(crate) struct SearchIndexStore {
    root: PathBuf,
    retention_ms: u64,
}

impl SearchIndexStore {
    /// Open the index rooted at `root`. An empty root disables the index.
    pub(crate) fn open(root: &str, retention_days: u32) -> CoreResult<Option<Self>> {
        if root.trim().is_empty() {
            return Ok(None);
        }
        let requested = super::source_registry::validate_absolute_path(
            Path::new(root.trim()),
            "indexStorageRoot",
        )?;
        fs::create_dir_all(&requested).map_err(CoreError::io)?;
        let root = fs::canonicalize(&requested).map_err(CoreError::io)?;
        Ok(Some(Self {
            root,
            retention_ms: Self::retention_ms(retention_days),
        }))
    }

    /// `0` and any value below one day mean "use the built-in default"; the
    /// index is never disabled through retention.
    fn retention_ms(retention_days: u32) -> u64 {
        let days = if retention_days == 0 {
            DEFAULT_INDEX_RETENTION_DAYS
        } else {
            retention_days
        };
        u64::from(days) * DAY_MS
    }

    fn manifest_path(&self) -> PathBuf {
        self.root.join(MANIFEST_FILE)
    }

    fn slot_path(&self, slot_id: u64) -> PathBuf {
        self.root.join(SLOTS_DIR).join(format!("{slot_id}.json"))
    }

    fn load_manifest(&self) -> CoreResult<IndexManifest> {
        let path = self.manifest_path();
        if !path.is_file() {
            return Ok(IndexManifest::default());
        }
        let bytes = fs::read(&path).map_err(CoreError::io)?;
        if bytes.is_empty() {
            return Ok(IndexManifest::default());
        }
        let manifest = serde_json::from_slice::<IndexManifest>(&bytes)
            .map_err(|_| CoreError::parse("搜索索引清单不是严格 schema"))?;
        if manifest.schema_version != SCHEMA_VERSION {
            return Ok(IndexManifest::default());
        }
        Ok(manifest)
    }

    /// Warm lookup, one entry per supplied source. Partial snapshots remain
    /// searchable but must not suppress network discovery.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lookup(
        &self,
        query: &SearchQuery,
        sources: &[LibrarySource],
        recursive: bool,
        level: u8,
        policy: &SecurityPolicy,
        operation: Option<&OperationHandle>,
        now_ms: u64,
    ) -> CoreResult<Vec<Option<SearchIndexSnapshot>>> {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let lock = root_lock(&self.root);
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let manifest = self.load_manifest()?;
        let mut snapshots = Vec::with_capacity(sources.len());
        for source in sources {
            let Some(scope_key) = scope_key(source, recursive, policy) else {
                snapshots.push(None);
                continue;
            };
            let slots = manifest
                .slots
                .iter()
                .filter(|slot| {
                    slot.source_id == source.source_id
                        && slot.scope_key == scope_key
                        && !self.is_expired(slot.scanned_at_ms, now_ms)
                })
                .collect::<Vec<_>>();
            if slots.is_empty() {
                snapshots.push(None);
                continue;
            }
            let mut entries = Vec::new();
            let mut complete = false;
            let mut partial = false;
            let mut title = String::new();
            for slot in slots {
                let Some(rows) = self.read_slot_entries(slot.slot_id)? else {
                    continue;
                };
                complete |= slot.complete;
                partial |= !slot.complete;
                title = slot.title.clone();
                entries.extend(rows);
            }
            if title.is_empty() && entries.is_empty() && !complete {
                snapshots.push(None);
                continue;
            }
            let mut ranked = dedupe_raw_entries(entries, policy)
                .into_iter()
                .filter_map(|entry| {
                    let rank = indexed_item_match_rank(&entry, query, level);
                    (rank >= 0).then_some((rank, entry))
                })
                .collect::<Vec<_>>();
            // Same rank sorts by real traversal depth first, then keeps the
            // slot's stored order (stable sort, no URL-derived depth).
            ranked.sort_by(|(left_rank, left), (right_rank, right)| {
                left_rank
                    .cmp(right_rank)
                    .then_with(|| left.depth.cmp(&right.depth))
            });
            let matched = ranked
                .into_iter()
                .map(|(rank, entry)| {
                    let mut item = entry.item;
                    item.path = entry.path;
                    item.depth = entry.depth;
                    item.rank = rank;
                    item.indexed = true;
                    item
                })
                .collect::<Vec<_>>();
            snapshots.push(Some(SearchIndexSnapshot {
                items: matched,
                title,
                complete: complete && !partial,
            }));
        }
        Ok(snapshots)
    }

    fn read_slot_entries(&self, slot_id: u64) -> CoreResult<Option<Vec<IndexEntry>>> {
        let path = self.slot_path(slot_id);
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(&path).map_err(CoreError::io)?;
        let slot = match serde_json::from_slice::<IndexSlotFile>(&bytes) {
            Ok(slot) => slot,
            Err(_) => return Ok(None),
        };
        if slot.schema_version != SCHEMA_VERSION || slot.slot_id != slot_id {
            return Ok(None);
        }
        Ok(Some(slot.entries))
    }

    fn is_expired(&self, scanned_at_ms: u64, now_ms: u64) -> bool {
        now_ms.saturating_sub(scanned_at_ms) > self.retention_ms
    }

    pub(crate) fn clear_scope(
        &self,
        source: &LibrarySource,
        recursive: bool,
        policy: &SecurityPolicy,
    ) -> CoreResult<()> {
        let Some(scope_key) = scope_key(source, recursive, policy) else {
            return Ok(());
        };
        let lock = root_lock(&self.root);
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut manifest = self.load_manifest()?;
        let removed = manifest
            .slots
            .iter()
            .filter(|slot| slot.source_id == source.source_id && slot.scope_key == scope_key)
            .map(|slot| slot.slot_id)
            .collect::<Vec<_>>();
        manifest
            .slots
            .retain(|slot| !(slot.source_id == source.source_id && slot.scope_key == scope_key));
        self.write_manifest(&manifest)?;
        self.remove_slot_files(removed);
        Ok(())
    }

    /// Persist a complete directory walk. `items` is the *full raw listing*
    /// observed by the walk, not the query hit set. A bounded or failed walk
    /// must never reach here with `complete = false`; that is a no-op so a
    /// partial scan cannot masquerade as a full index.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn store(
        &self,
        source: &LibrarySource,
        recursive: bool,
        complete: bool,
        title: &str,
        entries: &[IndexEntry],
        policy: &SecurityPolicy,
        now_ms: u64,
    ) -> CoreResult<()> {
        if !complete {
            return Ok(());
        }
        self.store_slot(source, recursive, true, title, entries, policy, now_ms)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn store_partial(
        &self,
        source: &LibrarySource,
        recursive: bool,
        title: &str,
        entries: &[IndexEntry],
        policy: &SecurityPolicy,
        now_ms: u64,
    ) -> CoreResult<()> {
        self.store_slot(source, recursive, false, title, entries, policy, now_ms)
    }

    #[allow(clippy::too_many_arguments)]
    fn store_slot(
        &self,
        source: &LibrarySource,
        recursive: bool,
        complete: bool,
        title: &str,
        entries: &[IndexEntry],
        policy: &SecurityPolicy,
        now_ms: u64,
    ) -> CoreResult<()> {
        let Some(scope_key) = scope_key(source, recursive, policy) else {
            return Ok(());
        };
        if entries.len() > MAX_SLOT_ITEMS {
            return Err(CoreError::remote("索引条目超过 50000 条，停止写入", false));
        }
        let lock = root_lock(&self.root);
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut manifest = self.load_manifest()?;
        let slot_id = manifest.next_slot_id.max(1);
        manifest.next_slot_id = slot_id.saturating_add(1);
        // Every replaced slot id for this scope, so their files can be removed
        // after the new manifest is committed.
        let replaced = manifest
            .slots
            .iter()
            .filter(|slot| {
                slot.source_id == source.source_id
                    && slot.scope_key == scope_key
                    && (complete || !slot.complete)
            })
            .map(|slot| slot.slot_id)
            .collect::<Vec<_>>();
        manifest.slots.retain(|slot| {
            !(slot.source_id == source.source_id
                && slot.scope_key == scope_key
                && (complete || !slot.complete))
        });
        let stored = entries
            .iter()
            .map(|entry| {
                let mut entry = entry.clone();
                entry.item.indexed = false;
                entry
            })
            .collect::<Vec<_>>();
        let slot_file = IndexSlotFile {
            schema_version: SCHEMA_VERSION,
            slot_id,
            entries: stored,
        };
        let bytes = serde_json::to_vec(&slot_file)
            .map_err(|_| CoreError::new("internal_error", "搜索索引序列化失败", false))?;
        super::source_registry::atomic_write(&self.slot_path(slot_id), &bytes, false)?;
        manifest.slots.push(IndexSlot {
            slot_id,
            source_id: source.source_id.clone(),
            scope_key,
            recursive,
            complete,
            scanned_at_ms: now_ms,
            title: title.to_owned(),
            item_count: entries.len(),
        });
        let expired = self.purge_expired(&mut manifest, now_ms);
        self.write_manifest(&manifest)?;
        // Only after the manifest commit succeeds do the orphaned slot files
        // from this scope and the expired slots become unreachable.
        self.remove_slot_files(replaced.into_iter().chain(expired));
        Ok(())
    }

    fn purge_expired(&self, manifest: &mut IndexManifest, now_ms: u64) -> Vec<u64> {
        let mut removed = Vec::new();
        manifest.slots.retain(|slot| {
            let expired = self.is_expired(slot.scanned_at_ms, now_ms);
            if expired {
                removed.push(slot.slot_id);
            }
            !expired
        });
        removed
    }

    fn remove_slot_files<I>(&self, slot_ids: I)
    where
        I: IntoIterator<Item = u64>,
    {
        for slot_id in slot_ids {
            let _ = fs::remove_file(self.slot_path(slot_id));
        }
    }

    fn write_manifest(&self, manifest: &IndexManifest) -> CoreResult<()> {
        let bytes = serde_json::to_vec(manifest)
            .map_err(|_| CoreError::new("internal_error", "搜索索引清单序列化失败", false))?;
        super::source_registry::atomic_write(&self.manifest_path(), &bytes, false)
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Stable traversal identity: source id plus the normalized root URL and the
/// folder scope plus the recursion choice. Recursive and non-recursive walks
/// of the same URL therefore occupy different slots.
pub(crate) fn scope_key(
    source: &LibrarySource,
    recursive: bool,
    policy: &SecurityPolicy,
) -> Option<String> {
    let target = parse_folder_target(&source.share_url);
    let normalized = normalize_public_share_url(&target.root_url, policy)
        .ok()
        .or_else(|| {
            validate_page_url(&target.root_url, policy)
                .ok()
                .map(|url| url.to_string())
        })?;
    Some(format!(
        "{}\n{}\n{}\n{}",
        source.source_id,
        normalized,
        target.folder_id,
        if recursive { "recursive" } else { "single" }
    ))
}

/// Collect the raw listing (all items, folders included) seen by a directory
/// walk for one source. Deduplicated by normalized item identity without
/// hashing, keeping the first real `path`/`depth` observation.
pub(crate) fn dedupe_raw_entries(
    entries: Vec<IndexEntry>,
    policy: &SecurityPolicy,
) -> Vec<IndexEntry> {
    let mut seen = HashSet::new();
    let mut output = Vec::with_capacity(entries.len());
    for entry in entries {
        let navigation = if entry.item.share_url.is_empty() {
            &entry.item.url
        } else {
            &entry.item.share_url
        };
        let normalized = validate_page_url(navigation, policy)
            .ok()
            .map(|url| url.to_string())
            .unwrap_or_else(|| navigation.clone());
        let key = format!(
            "{}\n{}\n{}",
            entry.item.title, normalized, entry.item.is_folder
        );
        if seen.insert(key) {
            output.push(entry);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, url: &str) -> LibrarySource {
        LibrarySource {
            source_id: id.to_owned(),
            title: format!("源-{id}"),
            share_url: url.to_owned(),
            password: String::new(),
        }
    }

    fn item(title: &str, url: &str) -> LibraryItem {
        LibraryItem {
            source_id: "s".to_owned(),
            title: title.to_owned(),
            url: url.to_owned(),
            share_url: url.to_owned(),
            ..LibraryItem::default()
        }
    }

    fn entry(title: &str, url: &str) -> IndexEntry {
        IndexEntry {
            item: item(title, url),
            path: title.to_owned(),
            depth: 0,
        }
    }

    fn store_at(root: &str) -> SearchIndexStore {
        SearchIndexStore::open(root, 30).unwrap().unwrap()
    }

    /// Every committed slot file under `root`. Used to simulate a slot that the
    /// manifest still lists but whose bytes are gone or unusable.
    fn slot_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(root.join(SLOTS_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn test_complete_walk_round_trips_without_network_and_marks_indexed() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        let raw = vec![
            entry("Alpha.apk", "https://www.lanzoux.com/ia"),
            entry("Beta.apk", "https://www.lanzoux.com/ib"),
        ];
        store
            .store(&source, false, true, "完整软件库", &raw, &policy, now)
            .unwrap();

        let hits = store
            .lookup(
                &SearchQuery::new("beta"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        let snapshot = hits[0].as_ref().expect("complete slot must be a hit");
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].title, "Beta.apk");
        assert!(
            snapshot.items[0].indexed,
            "an index byte must be labelled for callers"
        );
        assert_eq!(snapshot.title, "完整软件库");
    }

    #[test]
    fn test_recursive_and_single_scope_never_share_a_slot() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        store
            .store(
                &source,
                true,
                true,
                "递归库",
                &[entry("Only.apk", "https://www.lanzoux.com/ix")],
                &policy,
                now,
            )
            .unwrap();

        let single = store
            .lookup(
                &SearchQuery::new("only"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert!(
            single[0].is_none(),
            "a single-folder lookup must not reuse a recursive slot"
        );
        let recursive = store
            .lookup(
                &SearchQuery::new("only"),
                &[source],
                true,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert!(recursive[0].is_some());
    }

    #[test]
    fn test_partial_scan_is_never_persisted_as_a_warm_hit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        store
            .store(
                &source,
                false,
                false,
                "有限页",
                &[entry("Partial.apk", "https://www.lanzoux.com/ip")],
                &policy,
                now,
            )
            .unwrap();
        let hits = store
            .lookup(
                &SearchQuery::new("partial"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert!(
            hits[0].is_none(),
            "a bounded scan must not masquerade as a complete index"
        );
    }

    #[test]
    fn test_missing_slot_file_reports_a_miss_instead_of_an_empty_hit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        store
            .store(
                &source,
                false,
                true,
                "库",
                &[entry("Alpha.apk", "https://www.lanzoux.com/ia")],
                &policy,
                now,
            )
            .unwrap();
        let warm = store
            .lookup(
                &SearchQuery::new("alpha"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert!(warm[0].is_some(), "the seeded slot must be a warm hit");

        // The manifest still advertises the slot, but its file is gone. The
        // lookup must report a miss so the caller falls back to the network
        // instead of accepting a fabricated empty result.
        for slot in slot_files(directory.path()) {
            std::fs::remove_file(slot).unwrap();
        }
        let cold = store
            .lookup(
                &SearchQuery::new("alpha"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert!(
            cold[0].is_none(),
            "a missing slot file must be a miss, not an empty warm hit"
        );
    }

    #[test]
    fn test_corrupt_slot_file_reports_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        store
            .store(
                &source,
                false,
                true,
                "库",
                &[entry("Alpha.apk", "https://www.lanzoux.com/ia")],
                &policy,
                now,
            )
            .unwrap();
        for slot in slot_files(directory.path()) {
            std::fs::write(&slot, b"{ not the index schema }").unwrap();
        }
        let hits = store
            .lookup(
                &SearchQuery::new("alpha"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert!(
            hits[0].is_none(),
            "an unreadable slot must be a miss, not a fabricated empty hit"
        );
    }

    #[test]
    fn test_slot_expires_after_the_retention_window() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        store
            .store(
                &source,
                false,
                true,
                "库",
                &[entry("Old.apk", "https://www.lanzoux.com/io")],
                &policy,
                now,
            )
            .unwrap();
        let fresh = store
            .lookup(
                &SearchQuery::new("old"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert!(fresh[0].is_some());
        let expired_at = now + 31 * DAY_MS;
        let expired = store
            .lookup(
                &SearchQuery::new("old"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                expired_at,
            )
            .unwrap();
        assert!(
            expired[0].is_none(),
            "a slot older than the retention window must be cold again"
        );
    }

    #[test]
    fn test_replacing_a_scope_removes_the_orphaned_slot_file() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        store
            .store(
                &source,
                false,
                true,
                "旧库",
                &[entry("Old.apk", "https://www.lanzoux.com/io")],
                &policy,
                now,
            )
            .unwrap();
        store
            .store(
                &source,
                false,
                true,
                "新库",
                &[entry("New.apk", "https://www.lanzoux.com/in")],
                &policy,
                now + 1,
            )
            .unwrap();
        let slots = std::fs::read_dir(directory.path().join(SLOTS_DIR)).unwrap();
        assert_eq!(
            slots.count(),
            1,
            "replacing a scope must delete the orphaned slot file"
        );
        let hits = store
            .lookup(
                &SearchQuery::new("new"),
                std::slice::from_ref(&source),
                false,
                3,
                &policy,
                None,
                now + 1,
            )
            .unwrap();
        assert_eq!(hits[0].as_ref().unwrap().title, "新库");
    }

    #[test]
    fn test_parallel_writes_keep_both_sources() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        let first = source("one", "https://www.lanzoux.com/b111aaa");
        let second = source("two", "https://www.lanzoux.com/b222bbb");
        let mut handles = Vec::new();
        for (source, title) in [(first.clone(), "一库"), (second.clone(), "二库")] {
            let root = root.clone();
            let policy = policy.clone();
            handles.push(std::thread::spawn(move || {
                let store = store_at(&root);
                store
                    .store(
                        &source,
                        false,
                        true,
                        title,
                        &[entry(title, "https://www.lanzoux.com/ii")],
                        &policy,
                        now,
                    )
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let store = store_at(&root);
        let hits = store
            .lookup(
                &SearchQuery::new(""),
                &[first, second],
                false,
                3,
                &policy,
                None,
                now,
            )
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].is_some() && hits[1].is_some());
        assert_eq!(hits[0].as_ref().unwrap().title, "一库");
        assert_eq!(hits[1].as_ref().unwrap().title, "二库");
    }

    #[test]
    fn test_empty_root_disables_the_index() {
        assert!(SearchIndexStore::open("", 30).unwrap().is_none());
        assert!(SearchIndexStore::open("   ", 30).unwrap().is_none());
    }

    #[test]
    fn test_retention_zero_falls_back_to_thirty_days() {
        assert_eq!(SearchIndexStore::retention_ms(0), 30 * DAY_MS);
        assert_eq!(SearchIndexStore::retention_ms(30), 30 * DAY_MS);
        assert_eq!(SearchIndexStore::retention_ms(7), 7 * DAY_MS);
    }

    #[test]
    fn test_title_rank_band_wins_over_description_and_path() {
        let mut entry = entry("Tools", "https://www.lanzoux.com/it");
        entry.item.description = "tools".to_owned();
        entry.path = "Tools".to_owned();
        let rank = indexed_item_match_rank(&entry, &SearchQuery::new("tools"), 0);
        assert_eq!(rank, 0, "title match must win band 0, not take a minimum");
    }

    #[test]
    fn test_description_and_path_bands_are_offset() {
        let mut entry = entry("Unrelated", "https://www.lanzoux.com/iu");
        entry.item.description = "needle".to_owned();
        entry.path = "Folder/needle".to_owned();
        let query = SearchQuery::new("needle");
        assert_eq!(indexed_item_match_rank(&entry, &query, 0), 1000);
        entry.item.description = "nothing".to_owned();
        assert_eq!(indexed_item_match_rank(&entry, &query, 0), 2000);
        entry.path = "Folder/other".to_owned();
        assert_eq!(indexed_item_match_rank(&entry, &query, 0), -1);
    }

    #[test]
    fn test_backslash_query_matches_real_slash_path() {
        let mut entry = entry("Unrelated", "https://www.lanzoux.com/ib");
        entry.path = "/Tools/Editor".to_owned();
        let query = index_query("\\Tools\\Editor");
        let rank = indexed_item_match_rank(&entry, &query, 0);
        assert_eq!(rank, 2000, "backslash query must match a /-joined path");
    }

    #[test]
    fn test_same_rank_sorts_by_real_depth_then_stable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = store_at(&root);
        let source = source("one", "https://www.lanzoux.com/b123abc");
        let policy = SecurityPolicy::Production;
        let now = 1_700_000_000_000_u64;
        let mut deep = entry("Hit.apk", "https://www.lanzoux.com/deep");
        deep.path = "A/Deep/Hit.apk".to_owned();
        deep.depth = 2;
        let mut shallow = entry("Hit.apk", "https://www.lanzoux.com/shallow");
        shallow.path = "Hit.apk".to_owned();
        shallow.depth = 0;
        store
            .store(&source, true, true, "库", &[deep, shallow], &policy, now)
            .unwrap();
        let hits = store
            .lookup(
                &SearchQuery::new("hit"),
                std::slice::from_ref(&source),
                true,
                0,
                &policy,
                None,
                now,
            )
            .unwrap();
        let items = &hits[0].as_ref().unwrap().items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].depth, 0, "same rank keeps the shallow path first");
        assert_eq!(items[1].depth, 2);
    }
}
