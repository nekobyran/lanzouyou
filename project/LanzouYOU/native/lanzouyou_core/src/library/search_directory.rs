//! Directory-tree traversal for a source search.
//!
//! Kept in its own module so `search.rs` stays a coordinator with one clear
//! entry point. This module owns the folder queue, the page scans, and the raw
//! listing that feeds the persistent index; it uses only `pub(super)` helpers
//! from the parent search module.
//!
//! Every walk reports whether it reached a natural end. Only a walk that ended
//! because the server stopped advertising more results counts as complete, so a
//! bounded (`maxPages`) scan, a stalled paging loop, or a failed child folder can
//! never be published as a full index.

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use crate::{error::CoreResult, operation::OperationHandle};

use super::super::{
    browse::{directory_page_stalled, incomplete_pagination_error, Browser, PageProgress},
    matching::SearchQuery,
    model::{LibraryItem, LibrarySearchOptions, LibrarySource},
    rate_limit::RateLimiter,
    search_index::IndexEntry,
    session::LibraryTransport,
    url::SecurityPolicy,
};
use super::{
    append_matching, check_cancelled, search_folder_key, search_step_deadline,
    IncrementalPublisher, DIRECTORY_PAGE_SIZE,
};

type PageCallback<'a> = dyn Fn(&[IndexEntry]) -> CoreResult<()> + 'a;

/// One queued child folder plus the real traversal position it was found at.
/// Depth and path come from the parent chain, never from the folder URL.
#[derive(Clone)]
pub(super) struct QueuedFolder {
    pub(super) item: LibraryItem,
    pub(super) depth: u32,
    pub(super) path: String,
}

/// Enqueue a real child folder with its traversal position.
pub(super) fn enqueue_search_folder(
    queue: &mut VecDeque<QueuedFolder>,
    keys: &mut HashSet<String>,
    item: LibraryItem,
    depth: u32,
    path: String,
    policy: &SecurityPolicy,
) -> CoreResult<()> {
    if !item.is_folder || item.url.is_empty() {
        return Ok(());
    }
    let Some(key) = search_folder_key(&item.url, policy) else {
        return Ok(());
    };
    if keys.insert(key) {
        queue.push_back(QueuedFolder { item, depth, path });
    }
    Ok(())
}

fn join_path(parent: &str, title: &str) -> String {
    if parent.is_empty() {
        title.to_owned()
    } else {
        format!("{parent}/{title}")
    }
}

/// Walk one source's directory tree.
///
/// Returns `true` only when the whole traversal reached a natural end: the root
/// listing and every queued child folder ended on `hasMore == false` and no
/// child folder failed. Bounded page limits, stalled pagination and child errors
/// all report `false`.
#[allow(clippy::too_many_arguments)]
pub(super) fn search_directory_tree(
    source: &LibrarySource,
    root_browser: &mut Browser,
    query: &SearchQuery,
    options: &LibrarySearchOptions,
    policy: &SecurityPolicy,
    limiter: Arc<RateLimiter>,
    operation: Option<&OperationHandle>,
    items: &mut Vec<LibraryItem>,
    seen: &mut HashSet<String>,
    raw_entries: &mut Vec<IndexEntry>,
    publisher: Option<&IncrementalPublisher>,
    on_page: Option<&PageCallback<'_>>,
) -> CoreResult<bool> {
    let mut folders = VecDeque::new();
    let mut folder_keys = HashSet::new();
    if let Some(key) = search_folder_key(&source.share_url, policy) {
        folder_keys.insert(key);
    }
    let mut complete = scan_directory(
        root_browser,
        query,
        options,
        policy,
        operation,
        items,
        seen,
        raw_entries,
        0,
        "",
        &mut folders,
        &mut folder_keys,
        publisher,
        on_page,
    )?;

    let mut first_child_error = None;
    while let Some(folder) = folders.pop_front() {
        check_cancelled(operation)?;
        let mut nested_source = source.clone();
        nested_source.share_url = folder.item.url.clone();
        let nested_result = LibraryTransport::build(policy.clone()).and_then(|transport| {
            Browser::open_with_constraints(
                nested_source,
                transport,
                limiter.clone(),
                operation,
                Some(search_step_deadline()),
            )
        });
        check_cancelled(operation)?;
        let mut nested_browser = match nested_result {
            Ok(browser) => browser,
            Err(error) => {
                complete = false;
                first_child_error.get_or_insert(error);
                continue;
            }
        };
        match scan_directory(
            &mut nested_browser,
            query,
            options,
            policy,
            operation,
            items,
            seen,
            raw_entries,
            folder.depth,
            &folder.path,
            &mut folders,
            &mut folder_keys,
            publisher,
            on_page,
        ) {
            Ok(child_complete) => complete &= child_complete,
            Err(error) => {
                check_cancelled(operation)?;
                complete = false;
                first_child_error.get_or_insert(error);
            }
        }
    }
    check_cancelled(operation)?;
    match first_child_error {
        Some(error) => Err(error),
        None => Ok(complete),
    }
}

/// Scan one folder's pages.
///
/// Returns `true` when the scan stopped because the server reported no further
/// pages (`hasMore == false`) or an explicit end state. A caller `maxPages`
/// bound that truncates the walk returns `false`, so a limited scan is never
/// mistaken for a complete listing.
#[allow(clippy::too_many_arguments)]
fn scan_directory(
    browser: &mut Browser,
    query: &SearchQuery,
    options: &LibrarySearchOptions,
    policy: &SecurityPolicy,
    operation: Option<&OperationHandle>,
    items: &mut Vec<LibraryItem>,
    seen: &mut HashSet<String>,
    raw_entries: &mut Vec<IndexEntry>,
    depth: u32,
    parent_path: &str,
    folders: &mut VecDeque<QueuedFolder>,
    folder_keys: &mut HashSet<String>,
    publisher: Option<&IncrementalPublisher>,
    on_page: Option<&PageCallback<'_>>,
) -> CoreResult<bool> {
    let page_limit = options.page_limit();
    let mut first_folder_count = 0usize;
    let mut progress = PageProgress::new();
    let mut complete = false;
    for page in 1..=page_limit {
        if on_page.is_some() {
            if let Some(operation) = operation {
                operation.wait_for_transfer()?;
            }
        }
        let mut retried = false;
        let listing = loop {
            check_cancelled(operation)?;
            let listing = browser.browse_page_with_constraints(
                page,
                operation,
                Some(search_step_deadline()),
            )?;
            check_cancelled(operation)?;
            let page_keys = listing
                .items
                .iter()
                .map(|item| item.url.clone())
                .collect::<Vec<_>>();
            let empty_page = listing.items.is_empty();
            let progressed = progress.observe(&page_keys);
            let stalled = directory_page_stalled(listing.has_more, empty_page, page, progressed)
                || (retried && !empty_page && !progressed);
            if !stalled {
                break listing;
            }
            if retried {
                return Err(incomplete_pagination_error());
            }
            retried = true;
        };
        if page == 1 {
            first_folder_count = listing.api_folder_count;
        }
        let has_more = listing.has_more;
        let before = items.len();
        for item in listing.items {
            let item_path = join_path(parent_path, &item.title);
            if options.recursive_folders && item.is_folder {
                enqueue_search_folder(
                    folders,
                    folder_keys,
                    item.clone(),
                    depth + 1,
                    item_path.clone(),
                    policy,
                )?;
            }
            // Every listed entry is part of the raw directory index, whether or
            // not it matches the current query. The real path and depth travel
            // with it so a later warm hit ranks identically.
            raw_entries.push(IndexEntry {
                item: item.clone(),
                path: item_path.clone(),
                depth,
            });
            if on_page.is_none() {
                let mut item = item;
                item.path = item_path;
                item.depth = depth;
                append_matching(items, seen, item, query, Some(options.fuzzy_level), policy)?;
            }
        }
        if let Some(publisher) = publisher {
            publisher.publish_items(&items[before..])?;
        }
        if let Some(on_page) = on_page {
            on_page(raw_entries)?;
        }
        if !has_more {
            complete = true;
            break;
        }
    }

    if first_folder_count >= DIRECTORY_PAGE_SIZE && page_limit >= 2 {
        let mut folder_progress = PageProgress::new();
        // The folder listing is only complete when it stops on its own
        // (`hasMore == false`). A caller page bound that truncates it must not
        // leave the walk looking complete.
        complete = false;
        for page in 2..=page_limit {
            if on_page.is_some() {
                if let Some(operation) = operation {
                    operation.wait_for_transfer()?;
                }
            }
            check_cancelled(operation)?;
            let (page_items, raw_count) = browser.folder_page_with_constraints(
                page,
                operation,
                Some(search_step_deadline()),
            )?;
            check_cancelled(operation)?;
            let page_keys = page_items
                .iter()
                .map(|item| item.url.clone())
                .collect::<Vec<_>>();
            let empty_page = page_items.is_empty();
            let has_more = raw_count >= DIRECTORY_PAGE_SIZE;
            let before = items.len();
            for item in page_items {
                let item_path = join_path(parent_path, &item.title);
                if options.recursive_folders {
                    enqueue_search_folder(
                        folders,
                        folder_keys,
                        item.clone(),
                        depth + 1,
                        item_path.clone(),
                        policy,
                    )?;
                }
                raw_entries.push(IndexEntry {
                    item: item.clone(),
                    path: item_path.clone(),
                    depth,
                });
                if on_page.is_none() {
                    let mut item = item;
                    item.path = item_path;
                    item.depth = depth;
                    append_matching(items, seen, item, query, Some(options.fuzzy_level), policy)?;
                }
            }
            if let Some(publisher) = publisher {
                publisher.publish_items(&items[before..])?;
            }
            if let Some(on_page) = on_page {
                on_page(raw_entries)?;
            }
            let progressed = folder_progress.observe(&page_keys);
            if directory_page_stalled(has_more, empty_page, page, progressed) {
                return Err(incomplete_pagination_error());
            }
            if !has_more {
                complete = true;
                break;
            }
        }
    }
    Ok(complete)
}
