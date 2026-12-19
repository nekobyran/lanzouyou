//! Ordinary 蓝奏 save-entry lookup for the multi-account premium save flow.
//!
//! A public share page already carries its real save entry as either
//! `<div id="save"><a href=...>` or `https://api.ilanzou.com/unproved/pd/url...`.
//! `html::parse_page` extracts it into `ParsedPage::save_url`; this module
//! surfaces that value through the existing `browse::metadata` pipeline instead
//! of re-implementing the parser.
//!
//! No authorization is guessed here. When a share exposes no real save entry the
//! caller gets a clear error and must not invent an auth value.

use std::sync::Arc;

use super::model::{LibraryFolder, LibrarySource};
use super::premium_share::is_premium_share;
use super::rate_limit::RateLimiter;
use super::url::SecurityPolicy;
use crate::error::{CoreError, CoreResult};

/// The transfer entry point of a share, or a clear failure when there is none.
///
/// The value is taken verbatim from the parsed share metadata; HTML entities
/// such as `&amp;` are already decoded by `html::parse_page`, so the returned
/// address is safe to request as-is.
pub(crate) fn save_entry_of(folder: &LibraryFolder) -> CoreResult<String> {
    let entry = folder.save_url.trim();
    if entry.is_empty() {
        return Err(CoreError::new(
            "save_entry_unavailable",
            "当前源没有可用的保存入口",
            false,
        ));
    }
    Ok(entry.to_owned())
}

/// Resolves the ordinary save entry for a share link and password.
///
/// This runs the same metadata walk a normal library browse uses, so an access
/// code travels through the existing password flow. Premium (`ilanzou.com/s/`)
/// shares are refused: their transfer needs an authorization this path cannot
/// provide, and guessing one is not acceptable.
pub(crate) fn ordinary_save_entry(share_url: &str, password: &str) -> CoreResult<String> {
    if is_premium_share(share_url) {
        return Err(CoreError::new(
            "save_entry_unavailable",
            "优享分享需要实际授权，无法自动解析保存入口",
            false,
        ));
    }
    let source = LibrarySource {
        source_id: "premium-save-entry".to_owned(),
        title: String::new(),
        share_url: share_url.to_owned(),
        password: password.to_owned(),
    };
    let folder = super::browse::metadata(
        source,
        SecurityPolicy::Production,
        Arc::new(RateLimiter::production()),
    )?;
    save_entry_of(&folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_entry_is_required_and_taken_verbatim() {
        let mut folder = LibraryFolder::default();
        assert_eq!(
            save_entry_of(&folder).unwrap_err().code,
            "save_entry_unavailable"
        );
        folder.save_url = "  https://api.ilanzou.com/unproved/pd/url?id=1&sign=ab  ".to_owned();
        assert_eq!(
            save_entry_of(&folder).unwrap(),
            "https://api.ilanzou.com/unproved/pd/url?id=1&sign=ab"
        );
    }

    #[test]
    fn premium_shares_are_refused_without_guessing_authorization() {
        let error = ordinary_save_entry("https://www.ilanzou.com/s/alpha", "").unwrap_err();
        assert_eq!(error.code, "save_entry_unavailable");
    }
}
