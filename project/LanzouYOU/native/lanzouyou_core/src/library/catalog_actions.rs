//! Cross-restart favorites, recent and download records for catalog targets.
//!
//! A catalog row's `sourceId` is a short-lived random handle, so it can never be
//! kept as a durable credential. Every mutating action therefore re-confirms the
//! trusted [`CatalogTarget`] through `LibraryService::catalog_target` (the same
//! authority browse/metadata/download use) and passes the resolved target here.
//! The store keeps an explicit Rust-local copy of that target -- including the
//! access code, which never leaves this file -- and re-registers a fresh handle
//! whenever a record is read back. Each record also carries a stable `id`, so the
//! client can locate a row without trusting any URL or the expired handle.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{CoreError, CoreResult};

use super::{
    catalog::{CatalogItemRef, CatalogNodeKind, CatalogTarget},
    handle_registry,
    model::LibraryItem,
    source_registry,
};

const SCHEMA_VERSION: u32 = 1;
const MAX_RECENT: usize = 100;
const ID_BYTES: usize = 16;

static COLLECTION_WRITES: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum CatalogCollectionAction {
    Snapshot,
    ShortcutSet {
        slot: u32,
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        item_ref: Option<CatalogItemRef>,
        #[serde(default)]
        item: Option<LibraryItem>,
    },
    ShortcutRemove {
        slot: u32,
    },
    ShortcutResolve {
        slot: u32,
    },
    /// Add (`selected`) or remove a favorite. A new favorite is confirmed
    /// through `nodeId`/`itemRef`; a removal may instead name the stable
    /// `recordId`.
    Favorite {
        #[serde(default)]
        record_id: String,
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        item_ref: Option<CatalogItemRef>,
        #[serde(default)]
        item: Option<LibraryItem>,
        selected: bool,
    },
    /// Record a recent visit. The trusted target is re-confirmed through
    /// `nodeId`/`itemRef`.
    Recent {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        item_ref: Option<CatalogItemRef>,
        #[serde(default)]
        item: Option<LibraryItem>,
    },
    /// Record a download target in its own collection. Unlike recents this
    /// collection is never truncated, so a retry keeps working after the recent
    /// list has rolled over.
    Download {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        item_ref: Option<CatalogItemRef>,
        #[serde(default)]
        item: Option<LibraryItem>,
    },
    RemoveRecent {
        record_id: String,
    },
    /// Clear the recent list only; favorites and downloads are untouched.
    ClearRecent,
    /// Explicit user request to reveal a target's title, share URL and access
    /// code. This is the only action that returns the code, and the authority is
    /// still the canonical confirmed target.
    Share {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        item_ref: Option<CatalogItemRef>,
    },
    /// Resolve the one transfer entry point the Shell premium save dialog must
    /// follow. The access code stays inside the core: only a `request` object
    /// with the real save-entry URL, the title and a stable `key` leaves, and no
    /// `password`/`accessCode` field is returned because the entry itself
    /// carries the authority.
    PremiumTarget {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        item_ref: Option<CatalogItemRef>,
    },
    /// Read-only: rebuild one record's fresh handle so an adapter can retry a
    /// download through the trusted target instead of a stale handle.
    ResolveRecord {
        record_id: String,
    },
}

impl CatalogCollectionAction {
    /// The `(nodeId, itemRef)` a mutating action must confirm through the
    /// canonical catalog target resolver. `None` means the action is read-only
    /// or locates an existing record by its stable id.
    pub(crate) fn target_ref(&self) -> Option<(&str, Option<&CatalogItemRef>)> {
        match self {
            Self::Favorite {
                record_id,
                node_id,
                item_ref,
                selected,
                ..
            } => {
                if !selected && !record_id.trim().is_empty() {
                    None
                } else {
                    Some((node_id.as_str(), item_ref.as_ref()))
                }
            }
            Self::Recent {
                node_id, item_ref, ..
            }
            | Self::Download {
                node_id, item_ref, ..
            }
            | Self::Share {
                node_id, item_ref, ..
            }
            | Self::PremiumTarget {
                node_id, item_ref, ..
            } => Some((node_id.as_str(), item_ref.as_ref())),
            Self::Snapshot
            | Self::ShortcutSet { .. }
            | Self::ShortcutRemove { .. }
            | Self::ShortcutResolve { .. }
            | Self::RemoveRecent { .. }
            | Self::ClearRecent
            | Self::ResolveRecord { .. } => None,
        }
    }
}

pub(crate) fn catalog_target_identity(target: &CatalogTarget) -> String {
    json!([
        "target",
        target.share_url,
        target.is_folder,
        target.single_software
    ])
    .to_string()
}

/// Rust-local, password-bearing copy of a confirmed catalog target. It is never
/// serialized into a response; only the re-registered handle leaves the core.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredTarget {
    source_id: String,
    title: String,
    url: String,
    share_url: String,
    is_folder: bool,
    single_software: bool,
    password: String,
}

impl StoredTarget {
    fn from_target(target: &CatalogTarget) -> Self {
        Self {
            source_id: target.source_id.clone(),
            title: target.title.clone(),
            url: target.url.clone(),
            share_url: target.share_url.clone(),
            is_folder: target.is_folder,
            single_software: target.single_software,
            password: target.password.clone(),
        }
    }

    fn to_handle(&self) -> handle_registry::HandleTarget {
        handle_registry::HandleTarget {
            source_id: self.source_id.clone(),
            title: self.title.clone(),
            url: self.url.clone(),
            share_url: self.share_url.clone(),
            is_folder: self.is_folder,
            single_software: self.single_software,
            password: self.password.clone(),
        }
    }
}

/// Authoritative navigation URL. The client's `url` is never trusted, so this
/// always prefers the confirmed share URL and only falls back to the direct URL
/// when the target carries no share link at all.
fn navigation_url(share_url: &str, url: &str) -> String {
    if share_url.is_empty() {
        url.to_owned()
    } else {
        share_url.to_owned()
    }
}

/// Trusted identity used for de-duplication. Presentation fields never take
/// part, so a renamed row cannot smuggle in a second copy of one target. The
/// folder/kind flags stay part of the identity so a same-URL folder, a
/// single-software directory and a plain file never collapse together.
fn same_identity(left: &StoredTarget, right: &StoredTarget) -> bool {
    left.share_url == right.share_url
        && left.is_folder == right.is_folder
        && left.single_software == right.single_software
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRecord {
    id: String,
    target: StoredTarget,
    /// Presentation captured from the client row. Its `sourceId`, `url`,
    /// `shareUrl` and `isFolder` are overwritten on read and never trusted.
    item: LibraryItem,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollectionDocument {
    schema_version: u32,
    generation: u64,
    favorites: Vec<StoredRecord>,
    recent: Vec<StoredRecord>,
    downloads: Vec<StoredRecord>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShortcutDocument {
    schema_version: u32,
    records: Vec<ShortcutRecord>,
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum ShortcutRecord {
    Node {
        slot: u32,
        id: String,
        node_id: String,
        #[serde(default)]
        title: String,
    },
    Item {
        slot: u32,
        record: Box<StoredRecord>,
    },
}

impl ShortcutRecord {
    fn slot(&self) -> u32 {
        match self {
            Self::Node { slot, .. } | Self::Item { slot, .. } => *slot,
        }
    }
}

pub(crate) enum ConfirmedShortcut {
    Node(Box<super::catalog::CatalogNode>),
    Item(CatalogTarget),
}

fn shortcut_path(root: &str) -> CoreResult<PathBuf> {
    Ok(
        source_registry::validate_absolute_path(Path::new(root), "storageRoot")?
            .join("data")
            .join("library")
            .join("catalog-shortcuts.json"),
    )
}

fn read_shortcuts(root: &str) -> CoreResult<ShortcutDocument> {
    let path = shortcut_path(root)?;
    if !path.is_file() {
        return Ok(ShortcutDocument {
            schema_version: SCHEMA_VERSION,
            records: Vec::new(),
        });
    }
    let document: ShortcutDocument = serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| CoreError::parse("快捷项目数据无效"))?;
    if document.schema_version != SCHEMA_VERSION {
        return Err(CoreError::parse("快捷项目数据版本不支持"));
    }
    Ok(document)
}

fn shortcut_node(root: &str, node_id: &str) -> CoreResult<super::catalog::CatalogNode> {
    source_registry::with_registry(root, |registry| {
        let mut node = registry
            .all_catalog_nodes()?
            .into_iter()
            .find(|node| node.id == node_id)
            .ok_or_else(|| CoreError::new("catalog_record_not_found", "快捷项目已不可用", false))?;
        node.catalog_identity = registry.catalog_node_identity(&node)?;
        Ok(node)
    })
}

fn rebuild_shortcut(root: &str, record: &ShortcutRecord) -> CoreResult<Value> {
    match record {
        ShortcutRecord::Node {
            slot, id, node_id, ..
        } => Ok(json!({"slot":slot, "id":id, "node":shortcut_node(root, node_id)?})),
        ShortcutRecord::Item { slot, record } => {
            let mut value = rebuild_record(record)?;
            value["slot"] = json!(slot);
            Ok(value)
        }
    }
}

fn shortcut_snapshot(root: &str) -> CoreResult<Vec<Value>> {
    let document = read_shortcuts(root)?;
    document
        .records
        .iter()
        .map(|record| match rebuild_shortcut(root, record) {
            Err(error) if error.code == "catalog_record_not_found" => match record {
                ShortcutRecord::Node {
                    slot, id, title, ..
                } => Ok(json!({
                    "slot": slot, "id": id, "title": title,
                    "unavailable": true, "message": error.message,
                })),
                ShortcutRecord::Item { .. } => Err(error),
            },
            result => result,
        })
        .collect()
}

pub(crate) fn execute_shortcut(
    root: &str,
    action: CatalogCollectionAction,
    confirmed: Option<ConfirmedShortcut>,
) -> CoreResult<Value> {
    let lock = COLLECTION_WRITES
        .lock()
        .map_err(|_| CoreError::new("internal_error", "快捷项目索引已损坏", false))?;
    let mut document = read_shortcuts(root)?;
    match action {
        CatalogCollectionAction::ShortcutSet { slot, item, .. } => {
            let selected = confirmed.ok_or_else(|| CoreError::invalid("快捷项目目标未确认"))?;
            let id = document
                .records
                .iter()
                .find_map(|record| match record {
                    ShortcutRecord::Node {
                        slot: existing, id, ..
                    } if *existing == slot => Some(id.clone()),
                    ShortcutRecord::Item {
                        slot: existing,
                        record,
                    } if *existing == slot => Some(record.id.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| new_record_id("shortcut"));
            document.records.retain(|record| record.slot() != slot);
            document.records.push(match selected {
                ConfirmedShortcut::Node(node) => ShortcutRecord::Node {
                    slot,
                    id,
                    node_id: node.id,
                    title: node.title,
                },
                ConfirmedShortcut::Item(target) => ShortcutRecord::Item {
                    slot,
                    record: Box::new(StoredRecord {
                        id,
                        target: StoredTarget::from_target(&target),
                        item: stored_item(item, &target),
                    }),
                },
            });
        }
        CatalogCollectionAction::ShortcutRemove { slot } => {
            document.records.retain(|record| record.slot() != slot)
        }
        CatalogCollectionAction::ShortcutResolve { slot } => {
            let record = document
                .records
                .iter()
                .find(|record| record.slot() == slot)
                .ok_or_else(|| {
                    CoreError::new("catalog_record_not_found", "快捷项目已不存在", false)
                })?;
            return rebuild_shortcut(root, record);
        }
        _ => return Err(CoreError::invalid("快捷项目操作无效")),
    }
    document.records.sort_by_key(ShortcutRecord::slot);
    let bytes = serde_json::to_vec(&document).map_err(|_| CoreError::parse("快捷项目保存失败"))?;
    source_registry::atomic_write(&shortcut_path(root)?, &bytes, false)?;
    drop(lock);
    execute(root, CatalogCollectionAction::Snapshot, None)
}

fn store_path(root: &str) -> CoreResult<PathBuf> {
    Ok(
        source_registry::validate_absolute_path(Path::new(root), "storageRoot")?
            .join("data")
            .join("library")
            .join("catalog-collection.json"),
    )
}

fn read_document(path: &Path) -> CoreResult<CollectionDocument> {
    let bytes = fs::read(path).map_err(CoreError::io)?;
    let document: CollectionDocument = serde_json::from_slice(&bytes)
        .map_err(|_| CoreError::parse("软件库收藏数据无效，请保留当前数据并重试"))?;
    if document.schema_version != SCHEMA_VERSION {
        return Err(CoreError::parse("软件库收藏数据版本不支持"));
    }
    Ok(document)
}

fn empty_document() -> CollectionDocument {
    CollectionDocument {
        schema_version: SCHEMA_VERSION,
        generation: 0,
        favorites: Vec::new(),
        recent: Vec::new(),
        downloads: Vec::new(),
    }
}

fn new_record_id(prefix: &str) -> String {
    let mut bytes = [0_u8; ID_BYTES];
    OsRng.fill_bytes(&mut bytes);
    format!("{prefix}:{}", URL_SAFE_NO_PAD.encode(bytes))
}

/// Build the client-visible record: a fresh handle replaces the stored one, and
/// the authoritative url/kind come from the persisted target, not the client.
fn rebuild_record(record: &StoredRecord) -> CoreResult<Value> {
    let target = &record.target;
    let handle = handle_registry::register(target.to_handle())?;
    let mut item = record.item.clone();
    item.source_id = handle;
    item.url = navigation_url(&target.share_url, &target.url);
    item.share_url = target.share_url.clone();
    item.is_folder = target.is_folder;
    item.catalog_node_id.clear();
    item.catalog_identity = catalog_target_identity(&target.to_handle());
    item.catalog_kind = Some(catalog_target_kind(&target.to_handle()));
    Ok(json!({ "id": record.id.clone(), "item": item }))
}

pub(crate) fn catalog_target_kind(target: &CatalogTarget) -> CatalogNodeKind {
    if target.is_folder {
        CatalogNodeKind::RemoteSource
    } else if target.single_software {
        CatalogNodeKind::SingleSoftware
    } else if super::link_router::tokenize_links(&navigation_url(&target.share_url, &target.url))
        .ok()
        .and_then(|tokens| tokens.first().map(|token| token.kind))
        .is_some_and(|kind| {
            matches!(
                kind,
                super::link_router::LinkKind::External
                    | super::link_router::LinkKind::ProductRelease
            )
        })
    {
        CatalogNodeKind::Web
    } else {
        CatalogNodeKind::File
    }
}

/// Presentation carried into a stored record. Only descriptive fields survive
/// from the client row; every authority field is taken from the target and is
/// re-applied again on read.
fn stored_item(presentation: Option<LibraryItem>, target: &CatalogTarget) -> LibraryItem {
    let mut item = presentation.unwrap_or_default();
    item.source_id.clear();
    item.catalog_node_id.clear();
    item.catalog_identity = catalog_target_identity(target);
    item.catalog_kind = Some(catalog_target_kind(target));
    if item.title.is_empty() {
        item.title = target.title.clone();
    }
    item.url = if target.url.is_empty() {
        target.share_url.clone()
    } else {
        target.url.clone()
    };
    item.share_url = target.share_url.clone();
    item.is_folder = target.is_folder;
    item
}

/// Insert or refresh a record while keeping the original stable id for the same
/// trusted target, so re-favoriting or re-downloading never changes the key.
fn upsert(
    records: &mut Vec<StoredRecord>,
    mut record: StoredRecord,
    limit: Option<usize>,
) -> String {
    if let Some(existing) = records
        .iter()
        .find(|existing| same_identity(&existing.target, &record.target))
    {
        record.id = existing.id.clone();
    }
    let id = record.id.clone();
    records.retain(|existing| !same_identity(&existing.target, &record.target));
    records.insert(0, record);
    if let Some(limit) = limit {
        records.truncate(limit);
    }
    id
}

fn json_records(records: &[StoredRecord]) -> CoreResult<Vec<Value>> {
    records.iter().map(rebuild_record).collect()
}

fn snapshot(root: &str, document: &CollectionDocument) -> CoreResult<Value> {
    Ok(json!({
        "generation": document.generation,
        "favorites": json_records(&document.favorites)?,
        "recent": json_records(&document.recent)?,
        "downloads": json_records(&document.downloads)?,
        "shortcuts": shortcut_snapshot(root)?,
    }))
}

fn find_record<'a>(
    document: &'a CollectionDocument,
    record_id: &str,
) -> CoreResult<&'a StoredRecord> {
    document
        .favorites
        .iter()
        .chain(document.recent.iter())
        .chain(document.downloads.iter())
        .find(|record| record.id == record_id)
        .ok_or_else(|| {
            CoreError::new(
                "catalog_record_not_found",
                "收藏或下载记录已不存在，请刷新后重试",
                false,
            )
        })
}

/// The confirmed target is produced by `LibraryService::catalog_target`; a
/// mutating action without one is a programming error, not a client error.
fn require_target(confirmed: Option<CatalogTarget>) -> CoreResult<CatalogTarget> {
    confirmed.ok_or_else(|| CoreError::new("internal_error", "catalog 目标未确认", false))
}

/// Resolve the one transfer entry point the Shell premium dialog must follow.
///
/// This runs a metadata walk for an ordinary share, so the caller must invoke it
/// *outside* the collection write lock; it never touches the store. A premium
/// `ilanzou.com/s/` share keeps its own URL and lets the existing authorization
/// resolver find the real `auth` through the redirects. Nothing is guessed and
/// the access code never leaves the core: only `key`, `title` and the real entry
/// URL are returned.
pub(crate) fn premium_target(confirmed: Option<CatalogTarget>) -> CoreResult<Value> {
    let target = require_target(confirmed)?;
    let share_url = navigation_url(&target.share_url, &target.url);
    let url = if super::premium_share::is_premium_share(&share_url) {
        share_url.clone()
    } else {
        super::premium_save_bridge::ordinary_save_entry(&share_url, &target.password)?
    };
    let key = if share_url.is_empty() {
        target.source_id
    } else {
        share_url
    };
    Ok(json!({
        "request": { "key": key, "title": target.title, "url": url },
    }))
}

pub(crate) fn execute(
    storage_root: &str,
    action: CatalogCollectionAction,
    confirmed: Option<CatalogTarget>,
) -> CoreResult<Value> {
    // `PremiumTarget` needs a network metadata walk, so it is answered by
    // `premium_target` before the write lock is taken. Reaching it here means the
    // caller routed a network action through the store path.
    if matches!(action, CatalogCollectionAction::PremiumTarget { .. }) {
        return Err(CoreError::new(
            "internal_error",
            "catalog 优享目标不得经收藏存储路径处理",
            false,
        ));
    }
    let _lock = COLLECTION_WRITES
        .lock()
        .map_err(|_| CoreError::new("internal_error", "软件库收藏索引已损坏", false))?;
    let path = store_path(storage_root)?;
    let mut document = if path.is_file() {
        read_document(&path)?
    } else {
        empty_document()
    };
    let mut changed = false;
    // `download` echoes the exact record id it just wrote, so the client can
    // locate its row without matching on presentation fields or the renewed
    // handle. It is read straight from the trusted target's upsert result.
    let mut download_record_id: Option<String> = None;
    match action {
        CatalogCollectionAction::Snapshot => {}
        CatalogCollectionAction::ShortcutSet { .. }
        | CatalogCollectionAction::ShortcutRemove { .. }
        | CatalogCollectionAction::ShortcutResolve { .. } => {
            return Err(CoreError::invalid("快捷项目必须经快捷操作处理"));
        }
        CatalogCollectionAction::Favorite {
            record_id,
            item,
            selected,
            ..
        } => {
            if selected {
                let target = require_target(confirmed)?;
                let record = StoredRecord {
                    id: new_record_id("fav"),
                    target: StoredTarget::from_target(&target),
                    item: stored_item(item, &target),
                };
                upsert(&mut document.favorites, record, None);
                changed = true;
            } else if !record_id.trim().is_empty() {
                let before = document.favorites.len();
                document
                    .favorites
                    .retain(|existing| existing.id != record_id.trim());
                changed |= before != document.favorites.len();
            } else {
                let target = require_target(confirmed)?;
                let stored = StoredTarget::from_target(&target);
                let before = document.favorites.len();
                document
                    .favorites
                    .retain(|existing| !same_identity(&existing.target, &stored));
                changed |= before != document.favorites.len();
            }
        }
        CatalogCollectionAction::Recent { item, .. } => {
            let target = require_target(confirmed)?;
            let record = StoredRecord {
                id: new_record_id("rec"),
                target: StoredTarget::from_target(&target),
                item: stored_item(item, &target),
            };
            upsert(&mut document.recent, record, Some(MAX_RECENT));
            changed = true;
        }
        CatalogCollectionAction::Download { item, .. } => {
            let target = require_target(confirmed)?;
            let record = StoredRecord {
                id: new_record_id("dl"),
                target: StoredTarget::from_target(&target),
                item: stored_item(item, &target),
            };
            // No limit: a download retry must survive any recent-list rollover.
            download_record_id = Some(upsert(&mut document.downloads, record, None));
            changed = true;
        }
        CatalogCollectionAction::RemoveRecent { record_id } => {
            let before = document.recent.len();
            document
                .recent
                .retain(|existing| existing.id != record_id.trim());
            changed |= before != document.recent.len();
        }
        CatalogCollectionAction::ClearRecent => {
            changed |= !document.recent.is_empty();
            document.recent.clear();
        }
        CatalogCollectionAction::Share { .. } => {
            let target = require_target(confirmed)?;
            let share_url = navigation_url(&target.share_url, &target.url);
            let mut text = target.title.clone();
            if !share_url.is_empty() {
                text.push('\n');
                text.push_str(&share_url);
            }
            if !target.password.is_empty() {
                text.push('\n');
                text.push_str("提取码：");
                text.push_str(&target.password);
            }
            return Ok(
                json!({ "text": text, "title": target.title, "shareUrl": share_url, "accessCode": target.password }),
            );
        }
        CatalogCollectionAction::PremiumTarget { .. } => {
            return Err(CoreError::new(
                "internal_error",
                "catalog 优享目标不得经收藏存储路径处理",
                false,
            ));
        }
        CatalogCollectionAction::ResolveRecord { record_id } => {
            let record = find_record(&document, record_id.trim())?.clone();
            return rebuild_record(&record);
        }
    }
    if changed {
        document.generation += 1;
        let bytes =
            serde_json::to_vec(&document).map_err(|_| CoreError::parse("软件库收藏保存失败"))?;
        source_registry::atomic_write(&path, &bytes, false)?;
    }
    let mut value = snapshot(storage_root, &document)?;
    if let (Some(record_id), Some(object)) = (download_record_id, value.as_object_mut()) {
        object.insert("recordId".to_owned(), Value::String(record_id));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(share_url: &str, password: &str) -> CatalogTarget {
        CatalogTarget {
            source_id: "catalog-source".to_owned(),
            title: "Tool.apk".to_owned(),
            url: share_url.to_owned(),
            share_url: share_url.to_owned(),
            is_folder: false,
            single_software: false,
            password: password.to_owned(),
        }
    }

    fn favorite_action(share_url: &str) -> CatalogCollectionAction {
        CatalogCollectionAction::Favorite {
            record_id: String::new(),
            node_id: share_url.to_owned(),
            item_ref: None,
            item: Some(LibraryItem {
                title: "Tool.apk".to_owned(),
                url: "https://evil.example/client-controlled".to_owned(),
                ..LibraryItem::default()
            }),
            selected: true,
        }
    }

    fn ids(list: &Value) -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn shortcut_call(root: &str, action: Value) -> Value {
        let request = json!({"op":"catalog_collection", "storageRoot":root, "action":action});
        serde_json::from_str(&crate::dispatch::parser_dispatch_json(&request.to_string())).unwrap()
    }

    fn shortcut_ref(target: &CatalogTarget) -> Value {
        let handle =
            handle_registry::register(StoredTarget::from_target(target).to_handle()).unwrap();
        json!({"sourceId":handle,"title":"display", "url":"", "shareUrl":"", "folderId":"", "isFolder":target.is_folder})
    }


    #[test]
    fn test_shortcut_share_uses_confirmed_structured_target() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let trusted = target("https://www.lanzoux.com/ireal", "fixture-code");
        let mut item_ref = shortcut_ref(&trusted);
        item_ref["title"] = json!("untrusted title");
        item_ref["url"] = json!("https://example.org/untrusted");
        item_ref["shareUrl"] = json!("https://example.org/untrusted");
        let response = shortcut_call(root, json!({"action":"share", "itemRef":item_ref}));
        assert_eq!(response["ok"], true, "{response}");
        let data = &response["data"];
        assert_eq!(data["title"], trusted.title);
        assert_eq!(data["shareUrl"], trusted.share_url);
        assert_eq!(data["accessCode"], "fixture-code");
        let text = data["text"].as_str().unwrap();
        assert!(text.contains(&trusted.title));
        assert!(text.contains(&trusted.share_url));
        assert!(text.contains("fixture-code"));
        assert!(!text.contains("untrusted"));
    }

    #[test]
    fn test_shortcut_favorite_identity_survives_handle_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let file = target("https://www.lanzoux.com/ifile", "fixture-code");
        execute(root, favorite_action(&file.url), Some(file.clone())).unwrap();
        let first = execute(root, CatalogCollectionAction::Snapshot, None).unwrap();
        let second = execute(root, CatalogCollectionAction::Snapshot, None).unwrap();
        let first_item = &first["favorites"][0]["item"];
        let second_item = &second["favorites"][0]["item"];
        assert_ne!(first_item["sourceId"], second_item["sourceId"]);
        let identity = first_item["catalogIdentity"].as_str().unwrap();
        assert!(!identity.is_empty());
        assert_eq!(second_item["catalogIdentity"], identity);
        assert!(!identity.contains("fixture-code"));

        let other = target("https://www.lanzoux.com/iother", "fixture-code");
        execute(root, favorite_action(&other.url), Some(other)).unwrap();
        let mut folder = file.clone();
        folder.is_folder = true;
        execute(root, favorite_action(&folder.url), Some(folder)).unwrap();
        let snapshot = execute(root, CatalogCollectionAction::Snapshot, None).unwrap();
        let identities: Vec<_> = snapshot["favorites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["item"]["catalogIdentity"].as_str().unwrap())
            .collect();
        assert_eq!(identities.len(), 3);
        assert_ne!(identities[0], identities[1]);
        assert_ne!(identities[0], identities[2]);
        assert_ne!(identities[1], identities[2]);
        assert!(!snapshot.to_string().contains("fixture-code"));
    }

    #[test]
    fn test_shortcut_slots_restore_trusted_targets_and_keep_collections_independent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let mut folder = target("https://www.lanzoux.com/bfixture", "fixture-code");
        folder.is_folder = true;
        let file = target("https://www.lanzoux.com/ifile", "fixture-code");
        let web = target("https://example.org/page", "");
        let original = execute(root, favorite_action(&file.url), Some(file.clone())).unwrap();
        execute(
            root,
            CatalogCollectionAction::Recent {
                node_id: String::new(),
                item_ref: None,
                item: None,
            },
            Some(file.clone()),
        )
        .unwrap();

        for (slot, selected) in [(3, &folder), (0, &file), (5, &web)] {
            let response = shortcut_call(
                root,
                json!({"action":"shortcut_set", "slot":slot, "itemRef":shortcut_ref(selected)}),
            );
            assert_eq!(response["ok"], true, "{response}");
        }
        let snapshot = shortcut_call(root, json!({"action":"snapshot"}));
        assert_eq!(snapshot["ok"], true);
        let records = snapshot["data"]["shortcuts"].as_array().unwrap();
        assert_eq!(
            records
                .iter()
                .map(|row| row["slot"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 3, 5]
        );
        assert_eq!(
            snapshot["data"]["favorites"][0]["id"],
            original["favorites"][0]["id"]
        );
        assert_eq!(snapshot["data"]["recent"].as_array().unwrap().len(), 1);
        assert!(!snapshot.to_string().contains("fixture-code"));
        let stable_id = records[1]["id"].as_str().unwrap().to_owned();
        let first_handle = records[1]["item"]["sourceId"].as_str().unwrap().to_owned();
        let resolved = shortcut_call(root, json!({"action":"shortcut_resolve", "slot":3}));
        assert_eq!(resolved["ok"], true);
        assert_eq!(resolved["data"]["id"], stable_id);
        let second_handle = resolved["data"]["item"]["sourceId"].as_str().unwrap();
        assert_ne!(first_handle, second_handle);
        let restored = handle_registry::resolve(second_handle).unwrap();
        assert!(restored.is_folder);
        assert_eq!(restored.share_url, folder.share_url);
        let resolved_file = shortcut_call(root, json!({"action":"shortcut_resolve", "slot":0}));
        let file_handle = resolved_file["data"]["item"]["sourceId"].as_str().unwrap();
        assert!(!handle_registry::resolve(file_handle).unwrap().is_folder);
        let resolved_web = shortcut_call(root, json!({"action":"shortcut_resolve", "slot":5}));
        let web_url = resolved_web["data"]["item"]["url"].as_str().unwrap();
        assert_eq!(
            super::super::link_router::tokenize_links(web_url).unwrap()[0].kind,
            super::super::link_router::LinkKind::External
        );

        let replaced = shortcut_call(
            root,
            json!({"action":"shortcut_set", "slot":3, "itemRef":shortcut_ref(&file)}),
        );
        assert_eq!(replaced["ok"], true);
        let removed = shortcut_call(root, json!({"action":"shortcut_remove", "slot":3}));
        assert_eq!(removed["ok"], true);
        assert_eq!(
            removed["data"]["favorites"][0]["id"],
            original["favorites"][0]["id"]
        );
        assert_eq!(removed["data"]["recent"].as_array().unwrap().len(), 1);
        let missing = shortcut_call(root, json!({"action":"shortcut_resolve", "slot":3}));
        assert_eq!(missing["ok"], false);
    }

    #[test]
    fn test_shortcut_local_folder_is_restored_as_a_node_and_unknown_target_fails() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let mut registry = source_registry::SourceRegistry::open(directory.path()).unwrap();
        registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:shortcut-fixture","kind":1,"title":"Collection","members":[{"id":"folder","kind":3,"title":"Folder"}]}]}"#).unwrap();
        let selected = shortcut_call(
            root,
            json!({"action":"shortcut_set", "slot":2, "nodeId":"local:shortcut-fixture::folder"}),
        );
        assert_eq!(selected["ok"], true, "{selected}");
        let restored = shortcut_call(root, json!({"action":"shortcut_resolve", "slot":2}));
        assert_eq!(restored["ok"], true);
        assert_eq!(
            restored["data"]["node"]["id"],
            "local:shortcut-fixture::folder"
        );
        let rejected = shortcut_call(
            root,
            json!({"action":"shortcut_set", "slot":4, "nodeId":"local:missing"}),
        );
        assert_eq!(rejected["ok"], false);
        let invalid_handle = shortcut_call(
            root,
            json!({"action":"shortcut_set", "slot":4, "itemRef":{"sourceId":"item:missing","title":"","url":"https://example.org/untrusted","shareUrl":"","folderId":"","isFolder":true}}),
        );
        assert_eq!(invalid_handle["ok"], false);
    }

    #[test]
    fn test_shortcut_deleted_source_keeps_other_records_and_slot_manageable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        source_registry::with_registry(root, |registry| {
            let imported = registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:shortcut-deleted","kind":1,"title":"Deleted","members":[{"id":"one","kind":1,"title":"One","url":"https://www.lanzoux.com/ifirst"}]},{"v":2,"id":"local:shortcut-retained","kind":1,"title":"Retained","members":[{"id":"two","kind":1,"title":"Two","url":"https://www.lanzoux.com/isecond"}]}]}"#)?;
            assert_eq!(imported.added, 2);
            Ok(())
        }).unwrap();
        let file = target("https://www.lanzoux.com/ikept", "fixture-code");
        let favorite = execute(root, favorite_action(&file.url), Some(file)).unwrap();
        for (slot, node_id) in [
            (0, "local:shortcut-deleted"),
            (1, "local:shortcut-retained"),
        ] {
            let response = shortcut_call(
                root,
                json!({"action":"shortcut_set", "slot":slot, "nodeId":node_id}),
            );
            assert_eq!(response["ok"], true, "{response}");
        }
        source_registry::with_registry(root, |registry| {
            registry.delete_sources(1, vec!["local:shortcut-deleted".to_owned()])?;
            Ok(())
        })
        .unwrap();

        let snapshot = shortcut_call(root, json!({"action":"snapshot"}));
        assert_eq!(snapshot["ok"], true, "{snapshot}");
        let shortcuts = snapshot["data"]["shortcuts"].as_array().unwrap();
        assert_eq!(shortcuts.len(), 2);
        assert_eq!(shortcuts[0]["slot"], 0);
        assert_eq!(shortcuts[0]["unavailable"], true);
        assert!(shortcuts[0]["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(shortcuts[1]["node"]["id"], "local:shortcut-retained");
        assert_eq!(
            snapshot["data"]["favorites"][0]["id"],
            favorite["favorites"][0]["id"]
        );
        let unavailable = shortcut_call(root, json!({"action":"shortcut_resolve", "slot":0}));
        assert_eq!(unavailable["ok"], false);
        assert_eq!(unavailable["error"]["code"], "catalog_record_not_found");
        let replacement = shortcut_call(
            root,
            json!({"action":"shortcut_set", "slot":0, "nodeId":"local:shortcut-retained"}),
        );
        assert_eq!(replacement["ok"], true, "{replacement}");
        assert_eq!(
            replacement["data"]["shortcuts"][0]["node"]["id"],
            "local:shortcut-retained"
        );
        let removed = shortcut_call(root, json!({"action":"shortcut_remove", "slot":0}));
        assert_eq!(removed["ok"], true);
        assert_eq!(removed["data"]["shortcuts"].as_array().unwrap().len(), 1);
        assert_eq!(
            removed["data"]["favorites"][0]["id"],
            favorite["favorites"][0]["id"]
        );
    }

    #[test]
    fn test_favorite_persists_reloads_and_keeps_a_stable_id() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let share = "https://www.lanzoux.com/i-real";

        let first = execute(
            root,
            favorite_action(share),
            Some(target(share, "code-secret")),
        )
        .unwrap();
        let first_id = first["favorites"][0]["id"].as_str().unwrap().to_owned();
        // The response never carries the access code and never trusts the
        // client-supplied URL.
        let text = serde_json::to_string(&first).unwrap();
        assert!(!text.contains("code-secret"));
        assert!(!text.to_ascii_lowercase().contains("password"));
        assert_eq!(first["favorites"][0]["item"]["url"], share);

        // A later snapshot reads the persisted document back from disk.
        let reloaded = execute(root, CatalogCollectionAction::Snapshot, None).unwrap();
        assert_eq!(ids(&reloaded["favorites"]), vec![first_id.clone()]);
        assert_eq!(reloaded["favorites"][0]["item"]["url"], share);

        // Re-favoriting the same trusted target keeps the stable id.
        let again = execute(
            root,
            favorite_action(share),
            Some(target(share, "code-secret")),
        )
        .unwrap();
        assert_eq!(ids(&again["favorites"]), vec![first_id.clone()]);

        // The freshly registered handle resolves back to the trusted target.
        let handle = again["favorites"][0]["item"]["sourceId"].as_str().unwrap();
        let resolved = handle_registry::resolve(handle).unwrap();
        assert_eq!(resolved.share_url, share);
        assert_eq!(resolved.password, "code-secret");
    }

    #[test]
    fn test_resolve_record_returns_a_new_handle_and_downloads_survive() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let share = "https://www.lanzoux.com/i-download";

        let downloaded = execute(
            root,
            CatalogCollectionAction::Download {
                node_id: share.to_owned(),
                item_ref: None,
                item: None,
            },
            Some(target(share, "code-secret")),
        )
        .unwrap();
        let record_id = downloaded["downloads"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let first = execute(
            root,
            CatalogCollectionAction::ResolveRecord {
                record_id: record_id.clone(),
            },
            None,
        )
        .unwrap();
        let second = execute(
            root,
            CatalogCollectionAction::ResolveRecord {
                record_id: record_id.clone(),
            },
            None,
        )
        .unwrap();
        assert_eq!(first["id"], record_id);
        assert_ne!(
            first["item"]["sourceId"], second["item"]["sourceId"],
            "each resolve must register a new handle"
        );
        assert_eq!(first["item"]["url"], share);

        let missing = execute(
            root,
            CatalogCollectionAction::ResolveRecord {
                record_id: "dl:missing".to_owned(),
            },
            None,
        )
        .unwrap_err();
        assert_eq!(missing.code, "catalog_record_not_found");

        let after = execute(root, CatalogCollectionAction::Snapshot, None).unwrap();
        assert_eq!(after["downloads"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_upsert_bounds_recent_but_not_downloads() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        for index in 0..(MAX_RECENT + 5) {
            let share = format!("https://www.lanzoux.com/i-{index}");
            execute(
                root,
                CatalogCollectionAction::Recent {
                    node_id: share.clone(),
                    item_ref: None,
                    item: None,
                },
                Some(target(&share, "c")),
            )
            .unwrap();
            execute(
                root,
                CatalogCollectionAction::Download {
                    node_id: share.clone(),
                    item_ref: None,
                    item: None,
                },
                Some(target(&share, "c")),
            )
            .unwrap();
        }
        let snapshot = execute(root, CatalogCollectionAction::Snapshot, None).unwrap();
        assert_eq!(snapshot["recent"].as_array().unwrap().len(), MAX_RECENT);
        assert_eq!(
            snapshot["downloads"].as_array().unwrap().len(),
            MAX_RECENT + 5
        );
    }

    #[test]
    fn test_mutating_action_without_a_confirmed_target_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let error = execute(
            root,
            favorite_action("https://www.lanzoux.com/i-real"),
            None,
        )
        .unwrap_err();
        assert_eq!(error.code, "internal_error");
    }

    #[test]
    fn test_download_echoes_a_stable_record_id_across_handle_renewal() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let share = "https://www.lanzoux.com/i-stable";

        let first = execute(
            root,
            CatalogCollectionAction::Download {
                node_id: share.to_owned(),
                item_ref: None,
                item: None,
            },
            Some(target(share, "code-secret")),
        )
        .unwrap();
        let record_id = first["recordId"].as_str().unwrap().to_owned();
        assert!(record_id.starts_with("dl:"));
        // The row carries a freshly registered handle, so `sourceId` never
        // matches what the client sent; `recordId` is the only durable key.
        assert_ne!(first["downloads"][0]["item"]["sourceId"], share);
        assert_eq!(first["downloads"][0]["id"], record_id);

        // Re-downloading the same trusted target keeps the id but renews the
        // handle, and a reloaded document reports the same id again.
        let second = execute(
            root,
            CatalogCollectionAction::Download {
                node_id: share.to_owned(),
                item_ref: None,
                item: None,
            },
            Some(target(share, "code-secret")),
        )
        .unwrap();
        assert_eq!(second["recordId"], record_id);
        assert_ne!(
            first["downloads"][0]["item"]["sourceId"],
            second["downloads"][0]["item"]["sourceId"]
        );
        let reloaded = execute(root, CatalogCollectionAction::Snapshot, None).unwrap();
        assert_eq!(reloaded["downloads"][0]["id"], record_id);

        let resolved = execute(
            root,
            CatalogCollectionAction::ResolveRecord {
                record_id: record_id.clone(),
            },
            None,
        )
        .unwrap();
        assert_eq!(resolved["id"], record_id);
        assert_eq!(resolved["item"]["url"], share);
    }

    #[test]
    fn test_premium_target_returns_the_real_entry_without_the_access_code() {
        let mut premium = target("https://www.ilanzou.com/s/alpha", "code-secret");
        premium.share_url = "https://www.ilanzou.com/s/alpha".to_owned();
        // A premium share keeps its own URL and never runs the ordinary
        // metadata walk, so this test needs no network.
        let value = premium_target(Some(premium)).unwrap();
        assert_eq!(value["request"]["url"], "https://www.ilanzou.com/s/alpha");
        assert_eq!(value["request"]["key"], "https://www.ilanzou.com/s/alpha");
        assert_eq!(value["request"]["title"], "Tool.apk");
        let text = serde_json::to_string(&value).unwrap();
        assert!(!text.contains("code-secret"));
        assert!(!text.to_ascii_lowercase().contains("password"));
        assert!(!text.contains("accessCode"));
    }

    #[test]
    fn test_premium_target_is_never_routed_through_the_store_path() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let error = execute(
            root,
            CatalogCollectionAction::PremiumTarget {
                node_id: "file:one".to_owned(),
                item_ref: None,
            },
            Some(target("https://www.ilanzou.com/s/alpha", "code-secret")),
        )
        .unwrap_err();
        assert_eq!(error.code, "internal_error");
        assert!(!store_path(root).unwrap().is_file());
    }
}
