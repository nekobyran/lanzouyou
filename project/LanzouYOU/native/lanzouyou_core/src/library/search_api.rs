//! Source-local search API fast path.
//!
//! Isolated from `search.rs` so the coordinator keeps one clear entry point.
//! The fast path runs when the API bit in `modeMask` is enabled. It walks
//! `POST /search/s.php` pages and preserves the server's matches.

use std::collections::HashSet;

use crate::{
    error::{CoreError, CoreResult},
    operation::OperationHandle,
};

use super::super::{
    api::PageState,
    browse::{Browser, PageProgress},
    matching::SearchQuery,
    model::{LibraryItem, LibrarySearchOptions},
    url::SecurityPolicy,
};
use super::{append_matching, check_cancelled, search_step_deadline, IncrementalPublisher};

// Keep cancellation, budget, and mutable result state explicit at this private
// boundary so recursive network work cannot accidentally lose one of them.
#[allow(clippy::too_many_arguments)]
pub(super) fn search_remote_fast_path(
    browser: &mut Browser,
    query: &SearchQuery,
    options: &LibrarySearchOptions,
    policy: &SecurityPolicy,
    operation: Option<&OperationHandle>,
    items: &mut Vec<LibraryItem>,
    seen: &mut HashSet<String>,
    publisher: Option<&IncrementalPublisher>,
) -> CoreResult<()> {
    check_cancelled(operation)?;
    if !browser
        .ensure_search_capability_with_constraints(operation, Some(search_step_deadline()))?
    {
        return if !options.directory_enabled() {
            Err(CoreError::new(
                "search_api_unavailable",
                "此来源没有可用的搜索 API，可启用目录搜索后重试",
                false,
            ))
        } else {
            Ok(())
        };
    }
    let mut expected_total = None;
    let mut progress = PageProgress::new();
    for page in 1..=options.page_limit() {
        check_cancelled(operation)?;
        let page_state = browser.search_page_with_constraints(
            query.raw.as_str(),
            page,
            Some(search_step_deadline()),
            operation,
        )?;
        check_cancelled(operation)?;
        match page_state {
            PageState::End => break,
            PageState::Busy => continue,
            PageState::Items {
                items: page_items,
                total,
                ..
            } => {
                if let Some(total) = total {
                    expected_total = Some(total);
                }
                let page_keys = page_items
                    .iter()
                    .map(|item| item.url.clone())
                    .collect::<Vec<_>>();
                let before = items.len();
                for item in page_items {
                    // Server-side API matching is authoritative here.
                    append_matching(items, seen, item, query, None, policy)?;
                }
                if let Some(publisher) = publisher {
                    publisher.publish_items(&items[before..])?;
                }
                if expected_total.is_some_and(|total| seen.len() >= total) {
                    break;
                }
                // Golden parity: a page with unique raw entries keeps paging
                // alive even when nothing matched the query. Only a repeated
                // page fingerprint is a stall, and it only becomes an error
                // when the server promised more results than were reached.
                let progressed = progress.observe(&page_keys);
                if page > 1 && !progressed {
                    if expected_total.is_some_and(|total| seen.len() < total) {
                        return Err(CoreError::remote("源内搜索分页重复，结果未完整获取", false));
                    }
                    break;
                }
            }
        }
    }
    Ok(())
}
