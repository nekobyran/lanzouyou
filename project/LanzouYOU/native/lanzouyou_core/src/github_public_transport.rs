use std::time::Duration;

use reqwest::{redirect::Policy, Client, Url};
use tokio::task::JoinSet;

use crate::error::{CoreError, CoreResult};

pub(crate) fn anonymous_client() -> CoreResult<Client> {
    Client::builder()
        .use_rustls_tls()
        .redirect(Policy::none())
        .user_agent("LanzouYOU-Market")
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(CoreError::from_reqwest)
}

pub(crate) fn build_get_request(client: &Client, url: Url, fresh: bool) -> reqwest::RequestBuilder {
    let mut request = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json");
    if fresh {
        request = request.header(reqwest::header::CACHE_CONTROL, "no-cache");
    }
    request
}

pub(crate) fn validate_body_length(
    length: usize,
    limit: usize,
    complete: bool,
    size_error: fn() -> CoreError,
    empty_error: Option<fn() -> CoreError>,
) -> CoreResult<()> {
    if length > limit {
        return Err(size_error());
    }
    if complete && length == 0 {
        if let Some(error) = empty_error {
            return Err(error());
        }
    }
    Ok(())
}

pub(crate) fn candidate_urls(raw: &str) -> CoreResult<Vec<Url>> {
    let url = Url::parse(raw).map_err(|_| CoreError::invalid("公开仓库地址无效"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
    {
        return Err(CoreError::invalid("公开仓库地址无效"));
    }
    let host = url.host_str().unwrap_or_default();
    let parts: Vec<_> = url
        .path()
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let mirrors: &[&str] = match host {
        "raw.githubusercontent.com" if parts.len() >= 4 => {
            if let Some(query) = url.query() {
                let value = query.strip_prefix("lzp-refresh=").unwrap_or_default();
                let valid_number = |part: &str| {
                    !part.is_empty() && part.len() <= 32 && part.bytes().all(|b| b.is_ascii_digit())
                };
                let valid = match value.split_once('-') {
                    Some((stamp, sequence)) => valid_number(stamp) && valid_number(sequence),
                    None => valid_number(value),
                };
                if !valid {
                    return Err(CoreError::invalid("公开仓库地址查询无效"));
                }
            }
            &[
                "https://gh-proxy.com/",
                "https://ghfast.top/",
                "https://gh.llkk.cc/",
            ]
        }
        "api.github.com" if parts.len() == 3 && parts[0] == "repos" && url.query().is_none() => {
            &["https://gh-proxy.com/", "https://gh.llkk.cc/"]
        }
        "avatars.githubusercontent.com" | "github.com" => {
            let valid_name = |name: &str| {
                !name.is_empty()
                    && name.len() <= 39
                    && name.as_bytes()[0].is_ascii_alphanumeric()
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            };
            let valid_path = if host == "github.com" {
                parts.len() == 1 && parts[0].strip_suffix(".png").is_some_and(valid_name)
            } else {
                (parts.len() == 1 && valid_name(parts[0]))
                    || (parts.len() == 2
                        && parts[0] == "u"
                        && !parts[1].is_empty()
                        && parts[1].bytes().all(|b| b.is_ascii_digit()))
            };
            if !valid_path {
                return Err(CoreError::invalid("公开头像地址无效"));
            }
            if let Some(query) = url.query() {
                for pair in query.split('&') {
                    let (name, value) = pair.split_once('=').unwrap_or_default();
                    if !["v", "s", "size"].contains(&name)
                        || value.is_empty()
                        || value.len() > 6
                        || !value.bytes().all(|b| b.is_ascii_digit())
                    {
                        return Err(CoreError::invalid("公开头像地址查询无效"));
                    }
                }
            }
            &["https://gh-proxy.com/"]
        }
        _ => return Err(CoreError::invalid("公开仓库地址不受支持")),
    };
    let mirror_target = if host == "github.com" {
        let owner = parts[0].strip_suffix(".png").unwrap();
        let size = url
            .query_pairs()
            .find_map(|(key, value)| {
                if key == "s" || key == "size" {
                    value.parse::<u32>().ok().filter(|n| *n > 0 && *n <= 1024)
                } else {
                    None
                }
            })
            .unwrap_or(96);
        format!("https://avatars.githubusercontent.com/{owner}?s={size}")
    } else {
        raw.to_owned()
    };
    let mut candidates = vec![url];
    for mirror in mirrors {
        candidates.push(
            Url::parse(&format!("{mirror}{mirror_target}"))
                .map_err(|_| CoreError::invalid("公开仓库镜像地址无效"))?,
        );
    }
    Ok(candidates)
}

async fn first_valid_response<F>(
    mut jobs: JoinSet<CoreResult<Vec<u8>>>,
    validate: F,
) -> CoreResult<Vec<u8>>
where
    F: Fn(&[u8]) -> CoreResult<()>,
{
    let mut last_error = None;
    while let Some(result) = jobs.join_next().await {
        match result {
            Ok(Ok(bytes)) => match validate(&bytes) {
                Ok(()) => {
                    jobs.abort_all();
                    while jobs.join_next().await.is_some() {}
                    return Ok(bytes);
                }
                Err(error) => {
                    if last_error
                        .as_ref()
                        .is_none_or(|old: &CoreError| !old.retriable || error.retriable)
                    {
                        last_error = Some(error);
                    }
                }
            },
            Ok(Err(error))
                if last_error
                    .as_ref()
                    .is_none_or(|old: &CoreError| !old.retriable || error.retriable) =>
            {
                last_error = Some(error);
            }
            _ => {}
        }
    }
    Err(last_error.unwrap_or_else(|| CoreError::remote("公开仓库数据获取失败", true)))
}

pub(crate) fn get(
    url: &str,
    limit: usize,
    fresh: bool,
    validate: &dyn Fn(&[u8]) -> CoreResult<()>,
    status_error: fn(reqwest::StatusCode) -> CoreError,
    size_error: fn() -> CoreError,
    empty_error: Option<fn() -> CoreError>,
) -> CoreResult<Vec<u8>> {
    let candidates = candidate_urls(url)?;
    let runtime = crate::library::library_runtime()?;
    let client = anonymous_client()?;
    runtime.block_on(async move {
        let mut jobs = JoinSet::new();
        for candidate in candidates {
            let client = client.clone();
            jobs.spawn(async move {
                let mut response = build_get_request(&client, candidate, fresh)
                    .send()
                    .await
                    .map_err(CoreError::from_reqwest)?;
                if !response.status().is_success() {
                    return Err(status_error(response.status()));
                }
                if let Some(length) = response.content_length() {
                    if length > limit as u64 {
                        return Err(size_error());
                    }
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(CoreError::from_reqwest)? {
                    validate_body_length(
                        bytes.len().saturating_add(chunk.len()),
                        limit,
                        false,
                        size_error,
                        empty_error,
                    )?;
                    bytes.extend_from_slice(&chunk);
                }
                validate_body_length(bytes.len(), limit, true, size_error, empty_error)?;
                Ok(bytes)
            });
        }
        first_valid_response(jobs, validate).await
    })
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use reqwest::header;
    use tokio::sync::oneshot;
    use tokio::task::JoinSet;

    use super::{anonymous_client, candidate_urls, first_valid_response};
    use crate::error::CoreResult;

    const RAW: &str =
        "https://raw.githubusercontent.com/nekobyran/lanzouplus-market/main/market.json";

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime")
    }

    struct DropGuard(Arc<AtomicUsize>);

    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn invalid_200_body_does_not_win_then_valid_wins() {
        runtime().block_on(async {
            let (gate_tx, gate_rx) = oneshot::channel::<()>();
            let gate = Arc::new(Mutex::new(Some(gate_tx)));
            let invalid_count = Arc::new(AtomicUsize::new(0));

            let mut jobs: JoinSet<CoreResult<Vec<u8>>> = JoinSet::new();
            jobs.spawn(async move { Ok(b"<html>mirror error</html>".to_vec()) });
            jobs.spawn(async move { Ok(b"{\"schema\":2,\"repositories\":[]}".to_vec()) });
            jobs.spawn(async move {
                let _ = gate_rx.await;
                Ok(b"{\"schema\":1,\"repositories\":[]}".to_vec())
            });

            let validate = move |body: &[u8]| -> CoreResult<()> {
                let valid = serde_json::from_slice::<serde_json::Value>(body)
                    .ok()
                    .is_some_and(|value| {
                        value.get("schema").and_then(|value| value.as_i64()) == Some(1)
                            && value
                                .get("repositories")
                                .is_some_and(|value| value.is_array())
                    });
                if !valid && invalid_count.fetch_add(1, Ordering::SeqCst) == 1 {
                    if let Some(tx) = gate.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }
                if valid {
                    Ok(())
                } else {
                    Err(crate::error::CoreError::parse("invalid content"))
                }
            };
            let got = first_valid_response(jobs, validate)
                .await
                .expect("valid response after invalid 200");
            assert!(got.starts_with(b"{\"schema\":1"));
        });
    }

    #[test]
    fn all_oversize_responses_preserve_nonretryable_error() {
        runtime().block_on(async {
            let mut jobs: JoinSet<CoreResult<Vec<u8>>> = JoinSet::new();
            for _ in 0..3 {
                jobs.spawn(async {
                    Err(crate::error::CoreError::new(
                        "market_response_too_large",
                        "市场响应超过读取上限",
                        false,
                    ))
                });
            }
            let error = first_valid_response(jobs, |_| Ok(()))
                .await
                .expect_err("oversized responses must fail");
            assert_eq!(error.code, "market_response_too_large");
            assert!(!error.retriable);
        });
    }

    #[test]
    fn fastest_valid_wins_and_slow_pending_job_is_dropped() {
        runtime().block_on(async {
            let drops = Arc::new(AtomicUsize::new(0));
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let mut jobs: JoinSet<CoreResult<Vec<u8>>> = JoinSet::new();
            jobs.spawn(async move {
                started_rx.await.expect("slow job started");
                Ok(b"valid-catalog".to_vec())
            });
            let guard = Arc::clone(&drops);
            jobs.spawn(async move {
                let _guard = DropGuard(guard);
                let _ = started_tx.send(());
                pending::<CoreResult<Vec<u8>>>().await
            });

            let got = first_valid_response(jobs, |body| {
                if body == b"valid-catalog" {
                    Ok(())
                } else {
                    Err(crate::error::CoreError::parse("invalid content"))
                }
            })
            .await
            .expect("winner");
            assert_eq!(got, b"valid-catalog");
            assert_eq!(
                drops.load(Ordering::SeqCst),
                1,
                "slow pending job must actually be dropped"
            );
        });
    }

    #[test]
    fn candidate_urls_only_allows_public_fixed_routes() {
        let urls = candidate_urls(RAW).expect("raw catalog allowed");
        assert!(!urls.is_empty());
        assert_eq!(urls[0].host_str(), Some("raw.githubusercontent.com"));

        for ok in [
            "https://api.github.com/repos/owner/repo",
            "https://avatars.githubusercontent.com/u/1?s=40",
        ] {
            assert!(candidate_urls(ok).is_ok(), "should allow {ok}");
        }

        for bad in [
            "https://evil.example.com/market.json",
            "https://user:pass@raw.githubusercontent.com/nekobyran/lanzouplus-market/main/market.json",
            "https://raw.githubusercontent.com/nekobyran/lanzouplus-market/main/market.json?access_token=abc",
            "http://raw.githubusercontent.com/nekobyran/lanzouplus-market/main/market.json",
        ] {
            assert!(candidate_urls(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn anonymous_client_sends_no_auth_or_cookie() {
        let client = anonymous_client().expect("anonymous client");
        let req = client.get(RAW).build().expect("build request");
        assert_eq!(req.method(), reqwest::Method::GET);
        assert!(req.headers().get(header::AUTHORIZATION).is_none());
        assert!(req.headers().get(header::COOKIE).is_none());
    }

    #[test]
    fn public_github_real_repository_validators_reject_invalid_candidates() {
        use crate::{lzpmarket, lzpmarket_protocol};

        async fn choose<F>(bad: Vec<u8>, good: Vec<u8>, validate: F)
        where
            F: Fn(&[u8]) -> CoreResult<()>,
        {
            let (tx, rx) = oneshot::channel::<()>();
            let gate = Mutex::new(Some(tx));
            let mut jobs = JoinSet::new();
            jobs.spawn(async move { Ok(bad) });
            let expected = good.clone();
            jobs.spawn(async move {
                rx.await.expect("invalid candidate observed");
                Ok(good)
            });
            let winner = first_valid_response(jobs, |bytes| {
                let result = validate(bytes);
                if result.is_err() {
                    if let Some(tx) = gate.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }
                result
            })
            .await
            .expect("valid candidate");
            assert_eq!(winner, expected);
        }

        runtime().block_on(async {
            let target = lzpmarket::canonical_target("https://github.com/owner/lzpmarket-x")
                .unwrap();
            let metadata = br#"{"schema":1,"name":"lzpmarket-x","version":"1.0.0","versionMode":"semantic"}"#.to_vec();
            choose(b"<html>error</html>".to_vec(), metadata, |bytes| {
                lzpmarket::RepositoryMetadata::parse(bytes, &target).map(|_| ())
            })
            .await;

            let source = r#"{"version":2,"sources":[{"v":2,"id":"local:lanzoumax-tools","kind":1,"title":"工具合集","url":"","categories":["蓝奏云源"],"members":[{"id":"sample-app","parent":"","kind":1,"title":"示例软件","url":"https://example.lanzouy.com/i123456","categories":["蓝奏云源"]}]}]}"#;
            let valid_lzp = lzpmarket_protocol::encode_with_iv(source.as_bytes(), &[0; 16]).unwrap();
            choose(b"not-lzp".to_vec(), valid_lzp, |bytes| {
                let plain = lzpmarket_protocol::decode(bytes)?;
                crate::library::validate_market_source_bytes(&plain).map(|_| ())
            })
            .await;
            choose(vec![0xff], b"<html>valid UTF-8 README</html>".to_vec(), |bytes| {
                std::str::from_utf8(bytes)
                    .map(|_| ())
                    .map_err(|_| crate::error::CoreError::parse("README 不是有效的 UTF-8 文本"))
            })
            .await;
        });
    }

    #[test]
    fn public_github_repository_status_and_limit_keep_existing_error_contract() {
        let missing = crate::lzpmarket::repository_status_error(reqwest::StatusCode::NOT_FOUND);
        assert_eq!(missing.code, "repository_file_missing");
        assert!(!missing.retriable);
        let oversized = crate::lzpmarket::repository_too_large_error();
        assert_eq!(oversized.code, "repository_file_too_large");
        assert!(!oversized.retriable);
    }

    #[test]
    fn public_github_all_missing_or_oversize_preserve_repository_errors() {
        runtime().block_on(async {
            for code in ["repository_file_missing", "repository_file_too_large"] {
                let mut jobs: JoinSet<CoreResult<Vec<u8>>> = JoinSet::new();
                for _ in 0..2 {
                    jobs.spawn(
                        async move { Err(crate::error::CoreError::new(code, "fixture", false)) },
                    );
                }
                let error = first_valid_response(jobs, |_| Ok(()))
                    .await
                    .expect_err("all candidates failed");
                assert_eq!(error.code, code);
                assert!(!error.retriable);
            }
        });
    }

    #[test]
    fn public_github_mixed_missing_and_timeout_stays_retriable() {
        runtime().block_on(async {
            let mut jobs: JoinSet<CoreResult<Vec<u8>>> = JoinSet::new();
            let (timeout_done_tx, timeout_done_rx) = oneshot::channel::<()>();
            jobs.spawn(async move {
                let _ = timeout_done_tx.send(());
                Err(crate::error::CoreError::new("timeout", "请求超时", true))
            });
            jobs.spawn(async move {
                timeout_done_rx.await.expect("timeout task completed first");
                Err(crate::error::CoreError::new(
                    "repository_file_missing",
                    "公开仓库缺少根文件",
                    false,
                ))
            });
            let error = first_valid_response(jobs, |_| Ok(()))
                .await
                .expect_err("no candidate succeeded");
            assert_eq!(error.code, "timeout");
            assert!(error.retriable);
        });
    }

    #[test]
    fn public_github_owner_avatar_mirror_uses_avatar_cdn() {
        let urls = candidate_urls("https://github.com/example.png?size=96").unwrap();
        assert_eq!(urls[0].as_str(), "https://github.com/example.png?size=96");
        assert_eq!(
            urls[1].as_str(),
            "https://gh-proxy.com/https://avatars.githubusercontent.com/example?s=96"
        );
    }
}
