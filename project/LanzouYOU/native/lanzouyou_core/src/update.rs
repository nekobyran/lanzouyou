use std::io::Read;
use std::time::Duration;

use reqwest::{blocking::Client, redirect::Policy, StatusCode, Url};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{CoreError, CoreResult};

const GITHUB_RELEASES: &str =
    "https://api.github.com/repos/nekobyran/lanzouyou-download/releases?per_page=10";
const GITHUB_LATEST_STABLE: &str =
    "https://api.github.com/repos/nekobyran/lanzouyou-download/releases/latest";
const GITHUB_REPOSITORY: &str = "nekobyran/lanzouyou-download";

/// Stable reads the single "latest" object, so any number of newer alpha entries can
/// never push the current stable release out of a paginated list. Test reads the list.
fn release_endpoint(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Stable => GITHUB_LATEST_STABLE,
        UpdateChannel::Test => GITHUB_RELEASES,
    }
}

/// Outcome of the release HTTP status, split out so it can be tested without a network.
#[derive(Debug)]
enum StatusOutcome {
    Success,
    NoUpdate,
    Failure(CoreError),
}

/// The stable channel reads the single latest-release object, which GitHub answers with
/// 404 while the repository has no published final release; that is a normal "no update".
/// Every other non-success status, and any non-success status on the test channel, stays
/// a remote error.
fn classify_status(channel: UpdateChannel, status: StatusCode) -> StatusOutcome {
    if status.is_success() {
        return StatusOutcome::Success;
    }
    if channel == UpdateChannel::Stable && status == StatusCode::NOT_FOUND {
        return StatusOutcome::NoUpdate;
    }
    StatusOutcome::Failure(CoreError::remote(
        format!("更新请求失败 HTTP {}", status.as_u16()),
        status.is_server_error(),
    ))
}

fn runtime_asset_name() -> &'static str {
    if cfg!(target_os = "windows") {
        if cfg!(target_arch = "aarch64") {
            "LanzouYOU-windows-arm64.zip"
        } else {
            "LanzouYOU-windows-x64.zip"
        }
    } else if cfg!(target_arch = "arm") {
        "LanzouYOU-android-armeabi-v7a.apk"
    } else if cfg!(target_arch = "aarch64") {
        "LanzouYOU-android-arm64-v8a.apk"
    } else {
        "LanzouYOU-android-x86_64.apk"
    }
}
const RELEASE_JSON_LIMIT: u64 = 256 * 1024;
const MIRROR_PREFIXES: &[&str] = &[
    "https://gh.llkk.cc/",
    "https://gh-proxy.com/",
    "https://ghfast.top/",
];

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppUpdateInfo {
    pub version: String,
    pub body: String,
    pub asset_name: String,
    pub size: u64,
    pub github_url: String,
    pub download_urls: Vec<String>,
}

/// Update channel selected by the user. Stable excludes prereleases and alpha builds;
/// test accepts every valid non-draft release from this product's own repository.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpdateChannel {
    #[default]
    Stable,
    Test,
}

pub(crate) fn check_app(
    current_version: &str,
    prefer_mirror: bool,
    channel: UpdateChannel,
) -> CoreResult<Option<AppUpdateInfo>> {
    let current = parse_version(current_version)?;
    let client = Client::builder()
        .use_rustls_tls()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(7))
        .timeout(Duration::from_secs(10))
        .user_agent("LanzouYOU-Update")
        .build()
        .map_err(CoreError::from_reqwest)?;
    let response = client
        .get(release_endpoint(channel))
        .header("Accept", "application/vnd.github+json, application/json")
        .header("Accept-Encoding", "identity")
        .send()
        .map_err(CoreError::from_reqwest)?;
    match classify_status(channel, response.status()) {
        StatusOutcome::Success => {}
        StatusOutcome::NoUpdate => return Ok(None),
        StatusOutcome::Failure(error) => return Err(error),
    }
    if response
        .content_length()
        .is_some_and(|length| length > RELEASE_JSON_LIMIT)
    {
        return Err(CoreError::parse("更新信息过大"));
    }
    let mut bytes = Vec::new();
    response
        .take(RELEASE_JSON_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(CoreError::from)?;
    if bytes.len() as u64 > RELEASE_JSON_LIMIT {
        return Err(CoreError::parse("更新信息过大"));
    }
    let payload: Value =
        serde_json::from_slice(&bytes).map_err(|_| CoreError::parse("更新信息格式无效"))?;
    select_update(&payload, current, prefer_mirror, channel)
}

/// Stable consumes the single latest-release object; test consumes a release array and
/// keeps the semantically newest candidate. Exposed as a pure function for response tests.
fn select_update(
    payload: &Value,
    current: Version,
    prefer_mirror: bool,
    channel: UpdateChannel,
) -> CoreResult<Option<AppUpdateInfo>> {
    if channel == UpdateChannel::Stable {
        if payload
            .get("draft")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(None);
        }
        return parse_release(payload, current, prefer_mirror, channel);
    }
    let releases = payload
        .as_array()
        .ok_or_else(|| CoreError::parse("更新响应缺少版本列表"))?;
    let mut newest: Option<AppUpdateInfo> = None;
    for release in releases {
        if release["draft"] == true {
            continue;
        }
        if let Some(info) = parse_release(release, current.clone(), prefer_mirror, channel)? {
            if newest.as_ref().is_none_or(|previous| {
                parse_version(&info.version).unwrap() > parse_version(&previous.version).unwrap()
            }) {
                newest = Some(info);
            }
        }
    }
    Ok(newest)
}

fn parse_release(
    release: &Value,
    current: Version,
    prefer_mirror: bool,
    channel: UpdateChannel,
) -> CoreResult<Option<AppUpdateInfo>> {
    if release
        .get("draft")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(CoreError::parse("更新信息仍是草稿"));
    }
    let raw_tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let latest = parse_version(raw_tag)?;
    if channel == UpdateChannel::Stable
        && (latest.pre != semver::Prerelease::EMPTY
            || release
                .get("prerelease")
                .and_then(Value::as_bool)
                .unwrap_or(false))
    {
        return Ok(None);
    }
    if latest <= current {
        return Ok(None);
    }

    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreError::parse("更新信息缺少安装包"))?;
    let mut selected = None;
    for asset in assets {
        if asset.get("name").and_then(Value::as_str) != Some(runtime_asset_name())
            || asset
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|state| state != "uploaded")
        {
            continue;
        }
        if selected.is_some() {
            return Err(CoreError::parse("更新安装包不唯一"));
        }
        selected = Some(asset);
    }
    let asset = selected.ok_or_else(|| CoreError::parse("更新信息缺少指定安装包"))?;
    let size = asset
        .get("size")
        .and_then(Value::as_u64)
        .filter(|size| *size > 0)
        .ok_or_else(|| CoreError::parse("更新安装包大小无效"))?;
    let github_url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    validate_github_asset(github_url, raw_tag, runtime_asset_name())?;

    let mut mirrors = MIRROR_PREFIXES
        .iter()
        .map(|prefix| format!("{prefix}{github_url}"))
        .collect::<Vec<_>>();
    let mut download_urls = Vec::with_capacity(mirrors.len().saturating_add(1));
    if prefer_mirror {
        download_urls.append(&mut mirrors);
        download_urls.push(github_url.to_owned());
    } else {
        download_urls.push(github_url.to_owned());
        download_urls.append(&mut mirrors);
    }

    Ok(Some(AppUpdateInfo {
        version: normalize_version(raw_tag).to_owned(),
        body: release
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        asset_name: runtime_asset_name().to_owned(),
        size,
        github_url: github_url.to_owned(),
        download_urls,
    }))
}

fn parse_version(value: &str) -> CoreResult<Version> {
    Version::parse(normalize_version(value)).map_err(|_| CoreError::invalid("版本号格式无效"))
}

fn normalize_version(value: &str) -> &str {
    value.trim().strip_prefix('v').unwrap_or(value.trim())
}

fn validate_github_asset(value: &str, tag: &str, asset_name: &str) -> CoreResult<()> {
    let url = Url::parse(value).map_err(|_| CoreError::parse("GitHub 安装包地址无效"))?;
    let expected = format!("/{GITHUB_REPOSITORY}/releases/download/{tag}/{asset_name}");
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.path() != expected
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(CoreError::parse("GitHub 安装包地址不受信任"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_updates_use_semantic_order_and_the_current_architecture_asset() {
        let mut value = release("v1.0.3-alpha.10", runtime_asset_name());
        value["prerelease"] = Value::Bool(true);
        let info = parse_release(
            &value,
            parse_version("1.0.3-alpha.9").unwrap(),
            false,
            UpdateChannel::Test,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.version, "1.0.3-alpha.10");
        assert_eq!(info.asset_name, runtime_asset_name());
    }

    fn release(tag: &str, asset_name: &str) -> Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "body": "notes",
            "assets": [{
                "name": asset_name,
                "state": "uploaded",
                "size": 123456,
                "browser_download_url": format!(
                    "https://github.com/{GITHUB_REPOSITORY}/releases/download/{tag}/{asset_name}"
                )
            }]
        })
    }

    #[test]
    fn numeric_version_comparison_does_not_use_lexical_order() {
        let info = parse_release(
            &release("v1.10.0", runtime_asset_name()),
            parse_version("1.9.9").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.version, "1.10.0");
    }

    #[test]
    fn stable_release_requires_exact_android_asset() {
        let error = parse_release(
            &release("v1.0.2", "other.apk"),
            parse_version("1.0.1").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap_err();
        assert_eq!(error.message, "更新信息缺少指定安装包");
    }

    #[test]
    fn mirror_preference_only_changes_order_and_keeps_github_fallback() {
        let info = parse_release(
            &release("v1.0.2", runtime_asset_name()),
            parse_version("1.0.1").unwrap(),
            true,
            UpdateChannel::Stable,
        )
        .unwrap()
        .unwrap();
        assert!(info
            .download_urls
            .first()
            .unwrap()
            .starts_with("https://gh."));
        assert_eq!(info.download_urls.last().unwrap(), &info.github_url);
        assert_eq!(info.download_urls.len(), MIRROR_PREFIXES.len() + 1);
    }

    #[test]
    fn draft_is_not_accepted_as_a_published_update() {
        let mut value = release("v1.0.2", runtime_asset_name());
        value["draft"] = Value::Bool(true);
        assert!(parse_release(
            &value,
            parse_version("1.0.1").unwrap(),
            false,
            UpdateChannel::Test
        )
        .is_err());
    }

    #[test]
    fn current_or_older_release_is_not_an_update() {
        assert!(parse_release(
            &release("v1.0.1", runtime_asset_name()),
            parse_version("1.0.1").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn stable_channel_skips_alpha_tag_and_prerelease_flag() {
        let alpha = release("v1.0.4-alpha.1", runtime_asset_name());
        assert!(parse_release(
            &alpha,
            parse_version("1.0.3").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap()
        .is_none());

        let mut flagged = release("v1.0.4", runtime_asset_name());
        flagged["prerelease"] = Value::Bool(true);
        assert!(parse_release(
            &flagged,
            parse_version("1.0.3").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn stable_channel_accepts_a_plain_final_release() {
        let info = parse_release(
            &release("v1.0.4", runtime_asset_name()),
            parse_version("1.0.3").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.version, "1.0.4");
    }

    #[test]
    fn test_channel_accepts_prerelease_marked_alpha_above_current() {
        let mut value = release("v1.0.4-alpha.2", runtime_asset_name());
        value["prerelease"] = Value::Bool(true);
        let info = parse_release(
            &value,
            parse_version("1.0.4-alpha.1").unwrap(),
            false,
            UpdateChannel::Test,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.version, "1.0.4-alpha.2");
    }

    #[test]
    fn channel_defaults_to_stable_and_parses_serde_names() {
        assert_eq!(UpdateChannel::default(), UpdateChannel::Stable);
        let stable: UpdateChannel = serde_json::from_value(Value::String("stable".into())).unwrap();
        let test: UpdateChannel = serde_json::from_value(Value::String("test".into())).unwrap();
        assert_eq!(stable, UpdateChannel::Stable);
        assert_eq!(test, UpdateChannel::Test);
        assert_eq!(
            serde_json::to_value(UpdateChannel::Test).unwrap(),
            Value::String("test".into())
        );
    }

    #[test]
    fn stable_reads_single_latest_object_while_test_reads_the_list_endpoint() {
        assert_eq!(
            release_endpoint(UpdateChannel::Stable),
            GITHUB_LATEST_STABLE
        );
        assert_eq!(release_endpoint(UpdateChannel::Test), GITHUB_RELEASES);
        assert!(GITHUB_LATEST_STABLE.ends_with("/releases/latest"));
        assert!(!GITHUB_LATEST_STABLE.contains("per_page"));
        assert_eq!(GITHUB_REPOSITORY, "nekobyran/lanzouyou-download");
    }

    #[test]
    fn stable_selection_is_unaffected_by_a_newer_alpha_flood_in_the_list() {
        // A paginated list could hold only newer alphas and push a final release out of
        // the page entirely; the stable channel must not depend on that list at all.
        let flood: Vec<Value> = (0..12)
            .map(|index| {
                let mut value =
                    release(&format!("v1.1.0-alpha.{}", index + 1), runtime_asset_name());
                value["prerelease"] = Value::Bool(true);
                value
            })
            .collect();
        assert!(flood.len() > 10);
        assert_eq!(
            release_endpoint(UpdateChannel::Stable),
            GITHUB_LATEST_STABLE
        );

        // The test channel scans the full list and still picks the newest alpha.
        let from_list = select_update(
            &Value::Array(flood),
            parse_version("1.0.3").unwrap(),
            false,
            UpdateChannel::Test,
        )
        .unwrap()
        .unwrap();
        assert_eq!(from_list.version, "1.1.0-alpha.12");

        // Stable consumes the single latest object and still finds the final release.
        let info = select_update(
            &release("v1.0.4", runtime_asset_name()),
            parse_version("1.0.3").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.version, "1.0.4");

        // If the single latest object is itself an alpha, stable yields no update.
        let mut alpha_latest = release("v1.1.0-alpha.12", runtime_asset_name());
        alpha_latest["prerelease"] = Value::Bool(true);
        assert!(select_update(
            &alpha_latest,
            parse_version("1.0.4").unwrap(),
            false,
            UpdateChannel::Stable,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn test_channel_keeps_the_semantically_newest_candidate_from_a_list() {
        let mut list = vec![
            release("v1.1.0-alpha.2", runtime_asset_name()),
            release("v1.1.0-alpha.11", runtime_asset_name()),
            release("v1.0.9", runtime_asset_name()),
        ];
        for entry in list.iter_mut() {
            entry["prerelease"] = Value::Bool(true);
        }
        let payload = Value::Array(list);
        let info = select_update(
            &payload,
            parse_version("1.0.5").unwrap(),
            false,
            UpdateChannel::Test,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.version, "1.1.0-alpha.11");
    }

    #[test]
    fn test_channel_rejects_a_single_object_payload() {
        assert!(select_update(
            &release("v1.0.4", runtime_asset_name()),
            parse_version("1.0.3").unwrap(),
            false,
            UpdateChannel::Test,
        )
        .is_err());
    }

    #[test]
    fn stable_missing_latest_release_is_no_update() {
        assert!(matches!(
            classify_status(UpdateChannel::Stable, StatusCode::NOT_FOUND),
            StatusOutcome::NoUpdate
        ));
    }

    #[test]
    fn test_missing_release_list_stays_a_remote_error() {
        match classify_status(UpdateChannel::Test, StatusCode::NOT_FOUND) {
            StatusOutcome::Failure(error) => {
                assert_eq!(error.code, "remote_error");
                assert_eq!(error.message, "更新请求失败 HTTP 404");
                assert!(!error.retriable);
            }
            other => panic!("expected remote error, got {other:?}"),
        }
    }

    #[test]
    fn success_and_server_errors_keep_their_existing_meaning() {
        assert!(matches!(
            classify_status(UpdateChannel::Stable, StatusCode::OK),
            StatusOutcome::Success
        ));
        assert!(matches!(
            classify_status(UpdateChannel::Test, StatusCode::OK),
            StatusOutcome::Success
        ));
        match classify_status(UpdateChannel::Stable, StatusCode::INTERNAL_SERVER_ERROR) {
            StatusOutcome::Failure(error) => assert!(error.retriable),
            other => panic!("expected retriable failure, got {other:?}"),
        }
        match classify_status(UpdateChannel::Test, StatusCode::FORBIDDEN) {
            StatusOutcome::Failure(error) => assert!(!error.retriable),
            other => panic!("expected non-retriable failure, got {other:?}"),
        }
    }
}
