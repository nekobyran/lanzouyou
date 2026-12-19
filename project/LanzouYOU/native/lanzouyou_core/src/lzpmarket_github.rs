//! `lzp_market` 的 GitHub Star 支持：匿名计数与登录账号的 Star 状态。
//!
//! 端点语义取自 GitHub 官方 REST：`GET /repos/{owner}/{repo}` 的
//! `stargazers_count`；`GET /user/starred/{owner}/{repo}` 返回 204/404；
//! `PUT`/`DELETE` 成功均为空 204。同一组语义的公开实现参考
//! `nekobyran/lanzouplus` 的 `GithubAccountClient.java` 与
//! `MarketRepositoryClient.java`（含 10 分钟计数缓存）。

use crate::{
    error::{CoreError, CoreResult},
    github_market_projects::{github_api_client, github_api_origin, GithubClient, GithubSession},
    library::atomic_write,
    lzpmarket::{cache_key, now_ms, readme_lock, RepositoryTarget},
};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// 与 Java `MarketRepositoryClient` 公开计数缓存一致的十分钟。
const INFO_TTL_MS: u64 = 10 * 60 * 1000;

/// 持久化内容仅 URL / count / loadedAt，不含账号或凭据。
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedInfo {
    url: String,
    count: u64,
    loaded_at: u64,
}

fn failure() -> CoreError {
    CoreError::new("github_star_failed", "GitHub Star 状态查询失败", false)
}

fn unauthorized() -> CoreError {
    CoreError::new(
        "github_star_unauthorized",
        "GitHub 登录已失效，请重新登录",
        false,
    )
}

fn unconfirmed() -> CoreError {
    CoreError::new("github_star_unconfirmed", "GitHub Star 状态未能确认", false)
}

fn info_path(directory: &Path, target: &RepositoryTarget) -> PathBuf {
    directory
        .join("data")
        .join("library")
        .join("github-info")
        .join(format!("{}.json", cache_key(&target.canonical)))
}

fn read_info(path: &Path, canonical: &str) -> Option<CachedInfo> {
    let cached: CachedInfo = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (cached.url == canonical && now_ms().saturating_sub(cached.loaded_at) < INFO_TTL_MS)
        .then_some(cached)
}

fn write_info(path: &Path, canonical: &str, count: u64) -> CoreResult<()> {
    let record = CachedInfo {
        url: canonical.to_owned(),
        count,
        loaded_at: now_ms(),
    };
    let bytes = serde_json::to_vec(&record).map_err(|_| failure())?;
    atomic_write(path, &bytes, false)
}

/// 匿名 GET 固定 API 仓库元数据，读取真实 `stargazers_count`。
fn info_failure() -> CoreError {
    CoreError::new("github_info_failed", "GitHub 仓库 Star 数量查询失败", false)
}

fn fetch_stars(target: &RepositoryTarget, origin: Option<&str>) -> CoreResult<u64> {
    if origin.is_none() {
        let url = format!(
            "https://api.github.com/repos/{}/{}",
            target.owner, target.repo
        );
        let bytes = crate::github_public_transport::get(
            &url,
            512 * 1024,
            false,
            &|bytes| {
                let body: Value = serde_json::from_slice(bytes).map_err(|_| info_failure())?;
                body["stargazers_count"]
                    .as_u64()
                    .ok_or_else(info_failure)
                    .map(|_| ())
            },
            |_| info_failure(),
            info_failure,
            Some(info_failure),
        )
        .map_err(|_| info_failure())?;
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| info_failure())?;
        return body["stargazers_count"].as_u64().ok_or_else(info_failure);
    }
    let client = github_api_client().map_err(|_| info_failure())?;
    let base = github_api_origin(origin).map_err(|_| info_failure())?;
    let response = client
        .get(format!("{base}/repos/{}/{}", target.owner, target.repo))
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|_| info_failure())?;
    if !response.status().is_success() {
        return Err(info_failure());
    }
    let body: Value = response.json().map_err(|_| info_failure())?;
    body["stargazers_count"].as_u64().ok_or_else(info_failure)
}

/// 按仓库取匿名计数，十分钟内复用缓存；`force` 绕过。
///
/// 锁 key 同时含 storage 目录与 canonical 仓库，避免不同根共享锁；锁跨越
/// 请求与写盘，防止早发请求在 Star 后的 `force` 刷新中迟到覆盖新计数。
pub(crate) fn repository_info(
    directory: &Path,
    target: &RepositoryTarget,
    force: bool,
    origin: Option<&str>,
) -> CoreResult<Value> {
    let key = format!(
        "github-info:{}:{}",
        directory.display(),
        cache_key(&target.canonical)
    );
    let lock = readme_lock(&key);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let path = info_path(directory, target);
    let stars = match read_info(&path, &target.canonical) {
        Some(cached) if !force => cached.count,
        _ => {
            let count = fetch_stars(target, origin)?;
            write_info(&path, &target.canonical, count)?;
            count
        }
    };
    Ok(json!({ "repositoryUrl": target.canonical, "stars": stars }))
}

fn query_state(client: &GithubClient<'_>, path: &str) -> CoreResult<bool> {
    match client.send_status(Method::GET, path)? {
        StatusCode::NO_CONTENT => Ok(true),
        StatusCode::NOT_FOUND => Ok(false),
        StatusCode::UNAUTHORIZED => Err(unauthorized()),
        _ => Err(failure()),
    }
}

/// 写入必须 204，随后 GET 回读一致；回读任何失败一律 `github_star_unconfirmed`。
fn confirm_write(
    client: &GithubClient<'_>,
    path: &str,
    status: StatusCode,
    desired: bool,
) -> CoreResult<Value> {
    if status == StatusCode::UNAUTHORIZED {
        return Err(unauthorized());
    }
    if status != StatusCode::NO_CONTENT {
        return Err(failure());
    }
    let actual = query_state(client, path).map_err(|_| unconfirmed())?;
    if actual != desired {
        return Err(unconfirmed());
    }
    Ok(json!({ "starred": actual }))
}

/// `None` 查询、`true` PUT、`false` DELETE；会话不落盘、不跨账号复用。
pub(crate) fn star_state(
    target: &RepositoryTarget,
    session: &GithubSession,
    starred: Option<bool>,
    _origin: Option<&str>,
) -> CoreResult<Value> {
    let client = GithubClient::new(
        session,
        #[cfg(test)]
        _origin,
    )?;
    let path = format!("/user/starred/{}/{}", target.owner, target.repo);
    match starred {
        None => Ok(json!({ "starred": query_state(&client, &path)? })),
        Some(true) => confirm_write(
            &client,
            &path,
            client.send_status(Method::PUT, &path)?,
            true,
        ),
        Some(false) => confirm_write(
            &client,
            &path,
            client.send_status(Method::DELETE, &path)?,
            false,
        ),
    }
}
