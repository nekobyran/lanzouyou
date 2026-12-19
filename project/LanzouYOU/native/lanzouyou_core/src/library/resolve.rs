use std::{collections::BTreeMap, time::Duration};

use regex::Regex;
use reqwest::Url;
use serde_json::Value;

use crate::error::{CoreError, CoreResult};
use crate::operation::OperationHandle;

use super::{
    html::{capture, is_verification_challenge, parse_page, strip},
    model::LibraryResolved,
    network_profile::{self, NetworkScope},
    security::sanitize_access_code_error,
    session::{wait_cooperatively, LibraryTransport},
    url::{
        join_page_url, join_verification_url, normalize_public_share_url, same_origin_endpoint,
        same_origin_verification_endpoint, validate_page_url, SecurityPolicy,
    },
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct DirectExchangeDelays {
    pub initial: Duration,
    pub retry: Duration,
}

impl DirectExchangeDelays {
    #[cfg(test)]
    pub(crate) const ZERO: Self = Self {
        initial: Duration::ZERO,
        retry: Duration::ZERO,
    };

    pub(crate) const fn production() -> Self {
        Self {
            initial: Duration::from_millis(1_900),
            retry: Duration::from_millis(250),
        }
    }
}

pub(crate) fn resolve(
    source_id: &str,
    share_url: &str,
    password: &str,
    policy: SecurityPolicy,
    exchange_delays: DirectExchangeDelays,
    operation: Option<&OperationHandle>,
) -> CoreResult<LibraryResolved> {
    resolve_with_transport(
        source_id,
        share_url,
        password,
        policy,
        exchange_delays,
        operation,
    )
    .map(|(_, resolved, _)| resolved)
}

pub(crate) fn resolve_with_transport(
    source_id: &str,
    share_url: &str,
    password: &str,
    policy: SecurityPolicy,
    exchange_delays: DirectExchangeDelays,
    operation: Option<&OperationHandle>,
) -> CoreResult<(
    LibraryTransport,
    LibraryResolved,
    network_profile::UserAgentProfile,
)> {
    if source_id.trim().is_empty() {
        return Err(CoreError::invalid("sourceId 不能为空"));
    }
    if password.chars().count() > 64 || password.chars().any(char::is_control) {
        return Err(CoreError::invalid("分享密码格式无效"));
    }
    let canonical_share = normalize_public_share_url(share_url, &policy)?;
    validate_page_url(&canonical_share, &policy)?;
    if super::premium_share::is_premium_share(&canonical_share) {
        let transport = LibraryTransport::build(policy)?;
        let browser = super::premium_share::PremiumBrowser::open(
            super::model::LibrarySource {
                source_id: source_id.to_owned(),
                title: String::new(),
                share_url: canonical_share,
                password: password.to_owned(),
            },
            transport.clone(),
            operation,
            None,
        )?;
        return Ok((
            transport,
            browser.resolve(operation)?,
            network_profile::UserAgentProfile::DesktopChrome,
        ));
    }
    let routes = network_profile::candidates(&canonical_share, NetworkScope::Direct)?;
    let enforce_cooldown = matches!(&policy, SecurityPolicy::Production);
    let attempt_policy = policy.clone();
    let attempt_operation = operation.cloned();
    let attempt_password = password.to_owned();
    let (route, (transport, resolved)) =
        network_profile::race_candidates(routes, enforce_cooldown, move |route| {
        if let Some(operation) = attempt_operation.as_ref() {
            operation.check_cancelled()?;
        }
        let transport = LibraryTransport::build(attempt_policy.clone())?;
        let result = resolve_once(
            &transport,
            &route.url,
            &attempt_password,
            exchange_delays,
            route.agent.user_agent(),
            attempt_operation.as_ref(),
        )
        .map_err(|error| {
            if error.code == "share_cancelled" {
                error
            } else {
                sanitize_access_code_error(error, !attempt_password.is_empty())
            }
        })?;
        Ok((transport, result))
    })?;
    network_profile::observe_success(&canonical_share, NetworkScope::Direct, &route);
    Ok((transport, resolved, route.agent))
}

fn transfer_href(html: &str) -> String {
    let static_tp = capture(html, r#"(?is)<a[^>]+href=['\"]([^'\"]*/tp/[^'\"]*)"#);
    let static_tp = if static_tp.to_ascii_lowercase().contains("/tp/#") {
        String::new()
    } else {
        static_tp
    };
    first_non_empty(&[
        capture(
            html,
            r#"(?is)<a[^>]*id=['\"]downurl['\"][^>]*href=['\"]([^'\"]+)['\"]"#,
        ),
        capture(
            html,
            r#"(?is)<a[^>]*href=['\"]([^'\"]+)['\"][^>]*id=['\"]downurl['\"]"#,
        ),
        capture(
            html,
            r#"(?is)(?:[A-Za-z_$][A-Za-z0-9_$]*|document\.getElementById\([^)]*\))\.href\s*=\s*['\"]([^'\"]*/tp/[^'\"]+)['\"]"#,
        ),
        static_tp,
        capture(
            html,
            r#"(?is)<iframe[^>]*class=['\"][^'\"]*n_downlink[^'\"]*['\"][^>]*src=['\"]([^'\"]*/?fn\?[^'\"]+)['\"]"#,
        ),
        capture(
            html,
            r#"(?is)<iframe[^>]*src=['\"]([^'\"]*/?fn\?[^'\"]+)['\"][^>]*class=['\"][^'\"]*n_downlink[^'\"]*['\"]"#,
        ),
        capture(
            html,
            r#"(?is)<iframe[^>]+src=['\"]([^'\"]*/?fn\?[^'\"]+)['\"]"#,
        ),
    ])
}

fn js_string_values(html: &str, name: &str) -> Vec<String> {
    let pattern = format!(
        r#"(?is)(?:var|let|const)?\s*{}\s*=\s*['\"]([^'\"]+)['\"]"#,
        regex::escape(name)
    );
    let Ok(regex) = Regex::new(&pattern) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for captures in regex.captures_iter(html) {
        let Some(value) = captures.get(1).map(|value| value.as_str().trim()) else {
            continue;
        };
        if !value.is_empty() && !values.iter().any(|existing| existing == value) {
            values.push(value.to_owned());
        }
    }
    values
}

fn bootstrap_direct_href(html: &str, page_url: &str) -> String {
    let raw = first_non_empty(&[
        capture(
            html,
            r#"(?is)<a[^>]*id=['\"]ding['\"][^>]*href=['\"]([^'\"]+)['\"]"#,
        ),
        capture(
            html,
            r#"(?is)<a[^>]*href=['\"]([^'\"]+)['\"][^>]*id=['\"]ding['\"]"#,
        ),
        capture(
            html,
            r#"(?is)window\.location\.href\s*=\s*['\"](https?://[^'\"]+)['\"]"#,
        ),
    ]);
    if raw.is_empty() {
        return String::new();
    }
    Url::parse(page_url)
        .ok()
        .and_then(|base| base.join(&raw).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map(|url| url.to_string())
        .unwrap_or_default()
}

fn javascript_string_assignments(html: &str) -> BTreeMap<String, String> {
    let Ok(regex) = Regex::new(
        r#"(?is)(?:var|let|const)?\s*([A-Za-z_$][A-Za-z0-9_$]*)\s*=\s*['\"]([^'\"]*)['\"]"#,
    ) else {
        return BTreeMap::new();
    };
    // OpenList 的 findJSVarFunc 取最后一个非空赋值：`/fn?` 内页会先声明再在分支里覆盖，
    // 空字符串只表示该分支未命中，不能把已解析到的真实值抹掉。
    let mut values = BTreeMap::new();
    for captures in regex.captures_iter(html) {
        let Some(name) = captures.get(1).map(|value| value.as_str().to_owned()) else {
            continue;
        };
        let Some(value) = captures.get(2).map(|value| value.as_str().to_owned()) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        values.insert(name, value);
    }
    values
}

fn legacy_js_value(assignments: &BTreeMap<String, String>, raw: &str) -> String {
    let value = raw.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'')
            || (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
        {
            return value[1..value.len() - 1].to_owned();
        }
    }
    assignments.get(value).cloned().unwrap_or_default()
}

fn legacy_downprocess_fields(html: &str) -> BTreeMap<String, String> {
    let assignments = javascript_string_assignments(html);
    let Ok(objects) = Regex::new(r"(?is)data\s*[:=]\s*\{([^}]+)\}") else {
        return BTreeMap::new();
    };
    let Ok(pairs) = Regex::new(r#"['\"]?([A-Za-z0-9_]+)['\"]?\s*:\s*([^,}]+)"#) else {
        return BTreeMap::new();
    };
    let mut best = BTreeMap::new();
    let mut best_len = 0usize;
    for object in objects.captures_iter(html) {
        let Some(body) = object.get(1).map(|value| value.as_str()) else {
            continue;
        };
        let mut fields = BTreeMap::new();
        for pair in pairs.captures_iter(body) {
            let Some(key) = pair.get(1).map(|value| value.as_str()) else {
                continue;
            };
            let Some(raw) = pair.get(2).map(|value| value.as_str()) else {
                continue;
            };
            fields.insert(key.to_owned(), legacy_js_value(&assignments, raw));
        }
        if fields
            .get("action")
            .is_some_and(|value| value == "downprocess")
            && body.len() > best_len
        {
            best = fields;
            best_len = body.len();
        }
    }
    best
}

fn legacy_ajax_endpoint(html: &str) -> String {
    first_non_empty(&[
        capture(
            html,
            r#"(?is)url\s*:\s*['\"]([^'\"]*ajaxm?\.php[^'\"]*)['\"]"#,
        ),
        capture(
            html,
            r#"(?is)url\s*:\s*['\"]([^'\"]*ajax\.php[^'\"]*)['\"]"#,
        ),
    ])
}

fn direct_same_origin_ajax_endpoint(page_url: &str, raw: &str) -> CoreResult<String> {
    let page = Url::parse(page_url).map_err(|_| CoreError::parse("直链验证页面地址无效"))?;
    let endpoint = page
        .join(raw)
        .map_err(|_| CoreError::parse("直链验证接口地址无效"))?;
    if page.scheme() != endpoint.scheme()
        || page.host_str() != endpoint.host_str()
        || page.port_or_known_default() != endpoint.port_or_known_default()
        || !endpoint.path().ends_with("/ajax.php")
    {
        return Err(CoreError::parse("直链验证页面返回了非同源接口"));
    }
    Ok(endpoint.to_string())
}

fn resolve_secondary_verification_page(
    transport: &LibraryTransport,
    direct_page_url: &str,
    referer: &str,
    file_name: &str,
    user_agent: &str,
    exchange_delays: DirectExchangeDelays,
    operation: Option<&OperationHandle>,
) -> CoreResult<Option<LibraryResolved>> {
    let verify = transport.get_direct_text_constrained(
        direct_page_url,
        referer,
        user_agent,
        operation,
        None,
    )?;
    require_verification_free(&verify.url, &verify.html)?;
    let file = capture(&verify.html, r#"['\"]file['\"]\s*:\s*['\"]([^'\"]+)['\"]"#);
    let sign = capture(&verify.html, r#"['\"]sign['\"]\s*:\s*['\"]([^'\"]+)['\"]"#);
    if file.is_empty() || sign.is_empty() {
        return Ok(None);
    }
    let ajax_raw = first_non_empty(&[
        capture(
            &verify.html,
            r#"url\s*:\s*['\"]([^'\"]*ajax\.php[^'\"]*)['\"]"#,
        ),
        "ajax.php".to_owned(),
    ]);
    let ajax = direct_same_origin_ajax_endpoint(&verify.url, &ajax_raw)?;

    for exchange in 0..3 {
        if exchange > 0 {
            wait_cooperatively(exchange_delays.retry, operation, None)?;
        }
        for el in ["2", "1", "3"] {
            let mut form = BTreeMap::new();
            form.insert("file".to_owned(), file.clone());
            form.insert("el".to_owned(), el.to_owned());
            form.insert("sign".to_owned(), sign.clone());
            let raw = transport.post_direct_form_constrained(
                &ajax,
                &form,
                &verify.url,
                user_agent,
                operation,
                None,
            )?;
            require_verification_free(&verify.url, &raw)?;
            let data = parse_json(&raw)?;
            if integer(data.get("zt")) == Some(1) {
                let direct = string(data.get("url"));
                let lower = direct.to_ascii_lowercase();
                if (direct.starts_with("http://") || direct.starts_with("https://"))
                    && !lower.contains("signerror")
                    && !direct.contains("验证码错误")
                {
                    return Ok(Some(LibraryResolved {
                        url: transport
                            .validate_direct_url_constrained(&direct, operation, None)?
                            .to_string(),
                        file_name: file_name.to_owned(),
                    }));
                }
            }
            if !direct_exchange_pending(&data) {
                let error = direct_exchange_error(&data);
                if matches!(
                    error.code,
                    "password_required" | "share_cancelled" | "cancelled"
                ) {
                    return Err(error);
                }
            }
        }
    }
    Ok(None)
}

fn resolve_once(
    transport: &LibraryTransport,
    share_url: &str,
    password: &str,
    exchange_delays: DirectExchangeDelays,
    user_agent: &str,
    operation: Option<&OperationHandle>,
) -> CoreResult<LibraryResolved> {
    let share =
        transport.get_guarded_with_agent_constrained(share_url, "", user_agent, operation, None)?;
    require_verification_free(&share.url, &share.html)?;
    require_active_share(&share.html, &share.url)?;
    let title = clean_file_name(&strip(&capture(
        &share.html,
        r"(?is)<title[^>]*>(.*?)</title>",
    )));
    let transfer = transfer_href(&share.html);
    let page = if transfer.is_empty() {
        share.clone()
    } else {
        let target = join_page_url(&share.url, &transfer, &transport.policy)?;
        let page = transport.get_guarded_with_agent_constrained(
            target.as_str(),
            &share.url,
            user_agent,
            operation,
            None,
        )?;
        require_verification_free(&page.url, &page.html)?;
        require_active_share(&page.html, &page.url)?;
        page
    };

    let bootstrap_bases = js_string_values(&page.html, "vkjxld");
    let bootstrap_tokens = js_string_values(&page.html, "hyggid");
    if !bootstrap_bases.is_empty() && !bootstrap_tokens.is_empty() {
        let mut candidates = Vec::new();
        for base in bootstrap_bases.iter().rev() {
            for token in &bootstrap_tokens {
                for suffix in ["&lanosso2", ""] {
                    let candidate = format!("{base}{token}{suffix}");
                    if !candidates.contains(&candidate) {
                        candidates.push(candidate);
                    }
                }
            }
        }

        let mut last_error = None;
        let mut first_challenge = None;
        for bootstrap_raw in candidates {
            let attempt = (|| -> CoreResult<Option<LibraryResolved>> {
                let bootstrap =
                    join_verification_url(&page.url, &bootstrap_raw, &transport.policy)?;
                let verify = transport.get_guarded_verification_with_agent_constrained(
                    bootstrap.as_str(),
                    &page.url,
                    user_agent,
                    operation,
                    None,
                )?;
                require_verification_free(&verify.url, &verify.html)?;
                require_active_share(&verify.html, &verify.url)?;

                let immediate = bootstrap_direct_href(&verify.html, &verify.url);
                if !immediate.is_empty() {
                    return Ok(Some(LibraryResolved {
                        url: transport
                            .validate_direct_url_constrained(&immediate, operation, None)?
                            .to_string(),
                        file_name: title.clone(),
                    }));
                }

                let file = capture(&verify.html, r#"['\"]file['\"]\s*:\s*['\"]([^'\"]+)['\"]"#);
                let sign = capture(&verify.html, r#"['\"]sign['\"]\s*:\s*['\"]([^'\"]+)['\"]"#);
                if file.is_empty() || sign.is_empty() {
                    return Ok(None);
                }
                let ajax_raw = first_non_empty(&[
                    capture(
                        &verify.html,
                        r#"url\s*:\s*['\"]([^'\"]*ajax\.php[^'\"]*)['\"]"#,
                    ),
                    "ajax.php".to_owned(),
                ]);
                let ajax = same_origin_verification_endpoint(
                    &verify.url,
                    &ajax_raw,
                    "/ajax.php",
                    &transport.policy,
                )?;
                let mut form = BTreeMap::new();
                form.insert("file".to_owned(), file);
                form.insert("el".to_owned(), exchange_el_value(&verify.html));
                form.insert("sign".to_owned(), sign);
                for exchange in 0..3 {
                    let delay = if exchange == 0 {
                        exchange_delays.initial
                    } else {
                        exchange_delays.retry
                    };
                    wait_cooperatively(delay, operation, None)?;
                    let raw = transport.post_form_verification_constrained(
                        ajax.as_str(),
                        &form,
                        &verify.url,
                        user_agent,
                        operation,
                        None,
                    )?;
                    require_verification_free(&verify.url, &raw)?;
                    let data = parse_json(&raw)?;
                    if integer(data.get("zt")) == Some(1) {
                        let direct = string(data.get("url"));
                        let lower = direct.to_ascii_lowercase();
                        if (direct.starts_with("http://") || direct.starts_with("https://"))
                            && !lower.contains("signerror")
                            && !direct.contains("验证码错误")
                        {
                            return Ok(Some(LibraryResolved {
                                url: transport
                                    .validate_direct_url_constrained(&direct, operation, None)?
                                    .to_string(),
                                file_name: title.clone(),
                            }));
                        }
                    }
                    if !direct_exchange_pending(&data) {
                        return Err(direct_exchange_error(&data));
                    }
                }
                Ok(None)
            })();

            match attempt {
                Ok(Some(resolved)) => return Ok(resolved),
                Ok(None) => {}
                Err(error)
                    if matches!(
                        error.code,
                        "password_required" | "share_cancelled" | "cancelled"
                    ) =>
                {
                    return Err(error);
                }
                Err(error) => {
                    // The first verification challenge survives later candidate failures: a
                    // transport error must not mask the page that asked the user to verify.
                    if error.code == "verification_required" {
                        first_challenge.get_or_insert(error);
                    } else {
                        last_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_challenge {
            return Err(error);
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        return Err(CoreError::remote("蓝奏验证未返回真实直链", true));
    }

    // 2026-10 的 `/fn?` 内页没有 `data:{...}` 对象，签名来自 `wp_sign`，此时老解析会把
    // `ajaxdata` 误当成 sign。所以页面上只要出现 `wp_sign`，就用 OpenList `parseFnPage`
    // 对应的 fn 表单；否则继续走 `data:{...}` 老结构。
    let legacy = match crate::parser::fn_downprocess_fields(&page.html) {
        Some(fields) => fields,
        None => legacy_downprocess_fields(&page.html),
    };
    let sign = first_non_empty(&[
        legacy.get("sign").cloned().unwrap_or_default(),
        capture(&page.html, r#"ajaxdata\s*=\s*['\"]([^'\"]+)['\"]"#),
        capture(&page.html, r#"sign\s*[:=]\s*['\"]([^'\"]+)['\"]"#),
    ]);
    if sign.is_empty() {
        return Err(missing_signature_error(&page.html));
    }

    // 2026-10 的 `/fn?` 内页把接口地址放进 `var domain1/domain2`，可能是绝对地址；
    // legacy_ajax_endpoint 只认带引号的 `url:`，所以这里按候选顺序回退。
    let mut ajax_raw = first_non_empty(&[
        legacy_ajax_endpoint(&page.html),
        crate::parser::fn_ajax_endpoint(&page.html).unwrap_or_default(),
    ]);
    if ajax_raw.is_empty() {
        ajax_raw = "/ajaxm.php".to_owned();
    }
    let lower = ajax_raw.to_ascii_lowercase();
    let ajax_suffix = if lower.contains("ajaxfile.php") {
        "/ajaxfile.php"
    } else if lower.contains("ajaxm.php") {
        "/ajaxm.php"
    } else {
        "/ajax.php"
    };
    let ajax = same_origin_endpoint(&page.url, &ajax_raw, ajax_suffix, &transport.policy)?;

    let mut form = BTreeMap::new();
    form.insert("action".to_owned(), "downprocess".to_owned());
    form.insert("sign".to_owned(), sign);
    for key in ["websignkey", "signs", "websign", "kd", "ves"] {
        if let Some(value) = legacy.get(key).filter(|value| !value.is_empty()) {
            form.insert(key.to_owned(), value.clone());
        }
    }
    form.insert("p".to_owned(), password.to_owned());

    let raw = transport.post_form_constrained(
        ajax.as_str(),
        &form,
        &page.url,
        user_agent,
        operation,
        None,
    )?;
    require_verification_free(&page.url, &raw)?;
    let data = parse_json(&raw)?;
    if integer(data.get("zt")) != Some(1) {
        return Err(direct_exchange_error(&data));
    }
    let path = string(data.get("url"));
    let direct = if path.starts_with("https://") || path.starts_with("http://") {
        path.clone()
    } else {
        let domain = string(data.get("dom")).trim_end_matches('/').to_owned();
        if domain.is_empty() {
            return Err(CoreError::parse("蓝奏返回了无效直链域名"));
        }
        if path.starts_with('?') {
            format!("{domain}/file/{path}")
        } else {
            format!("{domain}/file/{}", path.trim_start_matches('/'))
        }
    };

    if path.starts_with('?') {
        if let Some(resolved) = resolve_secondary_verification_page(
            transport,
            &direct,
            &page.url,
            &title,
            user_agent,
            exchange_delays,
            operation,
        )? {
            return Ok(resolved);
        }
        return Err(CoreError::remote("蓝奏二次验证未返回真实直链", true));
    }

    Ok(LibraryResolved {
        url: transport
            .validate_direct_url_constrained(&direct, operation, None)?
            .to_string(),
        file_name: title,
    })
}

fn require_active_share(html: &str, page_url: &str) -> CoreResult<()> {
    let base_url = Url::parse(page_url).map_err(|_| CoreError::parse("分享页面 URL 无效"))?;
    if parse_page(html, &base_url).cancelled {
        Err(share_cancelled_error())
    } else {
        Ok(())
    }
}

/// A WAF/slider shell fetched inside the direct chain is a verification request, not a page to
/// classify: it must carry the url that served it so the caller can send the user there.
fn require_verification_free(url: &str, body: &str) -> CoreResult<()> {
    if is_verification_challenge(body) {
        Err(verification_required_error(url))
    } else {
        Ok(())
    }
}

fn verification_required_error(url: &str) -> CoreError {
    super::html::verification_required_error(url)
}

fn share_cancelled_error() -> CoreError {
    CoreError::new("share_cancelled", "分享已取消", false)
}

fn password_required_error() -> CoreError {
    CoreError::new("password_required", "分享需要正确的访问码", false)
}

fn missing_signature_error(html: &str) -> CoreError {
    let lowercase = html.to_ascii_lowercase();
    let compact = strip(html).split_whitespace().collect::<String>();
    let password_form = [
        "name=\"pwd\"",
        "name='pwd'",
        "id=\"pwd\"",
        "id='pwd'",
        "type=\"password\"",
        "type='password'",
    ]
    .iter()
    .any(|marker| lowercase.contains(marker));
    if password_form
        || ["请输入密码", "输入密码", "访问密码", "提取码"]
            .iter()
            .any(|marker| compact.contains(marker))
    {
        password_required_error()
    } else {
        CoreError::parse("未找到下载签名")
    }
}

/// The verification page may declare the exchange dialect with `down_r(n)`;
/// LanzouPlus uses that value and falls back to `2` when absent.
fn exchange_el_value(html: &str) -> String {
    let value = capture(html, r"down_r\(\s*(\d+)\s*\)");
    if value.is_empty() {
        "2".to_owned()
    } else {
        value
    }
}

fn direct_exchange_pending(data: &Value) -> bool {
    let info = first_non_empty(&[string(data.get("inf")), string(data.get("info"))]);
    if direct_exchange_terminal_info(&info) {
        return false;
    }
    if integer(data.get("zt")) == Some(1) {
        let direct = string(data.get("url"));
        return !(direct.starts_with("http://") || direct.starts_with("https://"));
    }
    info.is_empty()
        || info == "0"
        || ["稍后", "验证", "处理中", "等待"]
            .iter()
            .any(|marker| info.contains(marker))
}

fn direct_exchange_terminal_info(info: &str) -> bool {
    [
        "取消",
        "来晚",
        "删除",
        "不存在",
        "失效",
        "密码",
        "禁止",
        "违规",
        "封禁",
        "关闭",
        "拒绝",
        "错误",
        "失败",
    ]
    .iter()
    .any(|marker| info.contains(marker))
}

fn direct_exchange_error(data: &Value) -> CoreError {
    let info = first_non_empty(&[
        string(data.get("inf")),
        string(data.get("info")),
        "蓝奏解析失败".to_owned(),
    ]);
    if info.contains("取消") || info.contains("不存在") || info.contains("删除") {
        share_cancelled_error()
    } else if info.contains("密码") || info.contains("访问码") || info.contains("提取码") {
        password_required_error()
    } else {
        CoreError::remote(info, false)
    }
}

fn parse_json(raw: &str) -> CoreResult<Value> {
    serde_json::from_str(raw.trim_start_matches('\u{feff}').trim())
        .map_err(|_| CoreError::parse("蓝奏直链接口返回了无效 JSON"))
}

fn integer(value: Option<&Value>) -> Option<i64> {
    value.and_then(|entry| {
        entry
            .as_i64()
            .or_else(|| entry.as_str().and_then(|text| text.parse().ok()))
    })
}

fn string(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn first_non_empty(values: &[String]) -> String {
    values
        .iter()
        .find(|value| !value.trim().is_empty())
        .cloned()
        .unwrap_or_default()
}

fn clean_file_name(value: &str) -> String {
    let trimmed = value
        .trim()
        .trim_end_matches(" - 蓝奏云网盘")
        .trim_end_matches(" - 蓝奏云")
        .trim_end_matches("_蓝奏云")
        .trim();
    let mut cleaned = trimmed
        .chars()
        .map(|character| {
            if character.is_control() || r#"\\/:*?"<>|"#.contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect::<String>()
        .trim_matches(['.', ' '])
        .to_owned();
    if cleaned.is_empty() {
        return "download.bin".to_owned();
    }
    if crate::validation::safe_filename(&cleaned).is_err() {
        cleaned.insert(0, '_');
    }
    cleaned = truncate_file_name(&cleaned, 200);
    if crate::validation::safe_filename(&cleaned).is_ok() {
        cleaned
    } else {
        "download.bin".to_owned()
    }
}

fn truncate_file_name(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let (stem, extension) = value
        .rsplit_once('.')
        .filter(|(stem, extension)| {
            !stem.is_empty() && !extension.is_empty() && extension.len() <= 32
        })
        .map_or((value, ""), |(stem, extension)| (stem, extension));
    let suffix_bytes = if extension.is_empty() {
        0
    } else {
        extension.len() + 1
    };
    let stem_budget = max_bytes.saturating_sub(suffix_bytes);
    let mut truncated = String::new();
    for character in stem.chars() {
        if truncated.len() + character.len_utf8() > stem_budget {
            break;
        }
        truncated.push(character);
    }
    if truncated.is_empty() {
        return "download.bin".to_owned();
    }
    if !extension.is_empty() {
        truncated.push('.');
        truncated.push_str(extension);
    }
    truncated
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
        time::Instant,
    };

    use super::super::session::ANDROID_USER_AGENT;
    use super::*;

    #[test]
    fn dynamic_javascript_and_classic_iframe_transfer_targets_are_detected() {
        let html = r#"<script>document.getElementById('downurl').href='/tp/demo-file';</script>"#;
        assert_eq!(transfer_href(html), "/tp/demo-file");
        let variable =
            r#"<script>downloadTarget.href='https://www.lanzouk.com/tp/demo-file';</script>"#;
        assert_eq!(
            transfer_href(variable),
            "https://www.lanzouk.com/tp/demo-file"
        );
        assert_eq!(
            transfer_href(r#"<iframe class="n_downlink" src="/fn?token=classic"></iframe>"#),
            "/fn?token=classic"
        );
        assert_eq!(
            transfer_href(r#"<iframe src="/fn?token=fallback"></iframe>"#),
            "/fn?token=fallback"
        );
    }

    #[test]
    fn legacy_downprocess_fields_resolve_javascript_variables_generically() {
        let html = r#"
        <script>
          var sigv='sig-legacy', wk='web-key', sv='signs-value';
          $.ajax({
            url:'/ajax.php',
            data:{action:'downprocess',sign:sigv,websignkey:wk,signs:sv,websign:'web',kd:'1',ves:'2'}
          });
        </script>
        "#;
        let fields = legacy_downprocess_fields(html);
        assert_eq!(
            fields.get("action").map(String::as_str),
            Some("downprocess")
        );
        assert_eq!(fields.get("sign").map(String::as_str), Some("sig-legacy"));
        assert_eq!(
            fields.get("websignkey").map(String::as_str),
            Some("web-key")
        );
        assert_eq!(fields.get("signs").map(String::as_str), Some("signs-value"));
        assert_eq!(legacy_ajax_endpoint(html), "/ajax.php");
    }

    #[test]
    fn javascript_string_assignments_keep_last_non_empty_value() {
        let html = "var down_1=''; var wp_sign=''; var wp_sign='kept'; var lanosso=''; var lanosso='final';";
        let values = javascript_string_assignments(html);
        assert_eq!(values.get("wp_sign").map(String::as_str), Some("kept"));
        assert_eq!(values.get("lanosso").map(String::as_str), Some("final"));
        assert!(!values.contains_key("down_1"));
    }

    #[test]
    fn current_fn_page_uses_wp_sign_not_ajaxdata_for_signature() {
        let html = r#"
        <script>
          var wp_sign='sign-from-wp'; var ajaxdata='guard-value'; var kdns=1;
          if (typeof(killdns)=='undefined'){ var kdns = 0; }
        </script>
        var domain1='https://wwc.lanzoub.com/ajaxfile.php?file=315614084';
        "#;
        let fields = crate::parser::fn_downprocess_fields(html).unwrap();
        assert_eq!(fields["sign"], "sign-from-wp");
        assert_eq!(fields["websignkey"], "guard-value");
        assert_eq!(fields["signs"], "guard-value");
        assert_eq!(fields["websign"], "2");
        assert_eq!(fields["kd"], "1");
        assert_eq!(fields["ves"], "1");
        assert_eq!(
            crate::parser::fn_ajax_endpoint(html).as_deref(),
            Some("https://wwc.lanzoub.com/ajaxfile.php?file=315614084")
        );
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 2048];
        loop {
            let count = stream.read(&mut buffer).unwrap_or(0);
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(split) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..split + 4]);
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if bytes.len() >= split + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn test_resolve_uses_page_declared_el_dialect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = match index {
                    0 => format!(
                        r#"<title>工具.apk - 蓝奏云</title><script>var vkjxld='{server_origin}/file/bootstrap?';var hyggid='token';</script>"#
                    ),
                    1 => {
                        assert!(request.starts_with("GET /file/bootstrap?token"));
                        r#"<script>var data={'file':'file-id','sign':'sign-id','url':'ajax.php'};down_r(3);</script>"#
                            .to_owned()
                    }
                    _ => {
                        assert!(request.starts_with("POST /file/ajax.php "));
                        let request_body = request
                            .split_once("\r\n\r\n")
                            .map(|(_, body)| body)
                            .unwrap_or_default();
                        assert!(request_body.contains("el=3"));
                        format!(r#"{{"zt":1,"url":"{server_origin}/file/app.apk"}}"#)
                    }
                };
                respond(&mut stream, &body);
            }
        });
        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .unwrap();
        assert_eq!(result.url, format!("{origin}/file/app.apk"));
        assert_eq!(exchange_el_value("<script>down_r( 7 )</script>"), "7");
        assert_eq!(exchange_el_value("<html>no dialect</html>"), "2");
        server.join().unwrap();
    }

    #[test]
    fn test_resolve_standard_flow_sends_password_and_returns_validated_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let direct = format!("{origin}/file/app.apk");
        let server_direct = direct.clone();
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = if index == 0 {
                    r#"<title>工具.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#
                        .to_owned()
                } else {
                    assert!(request.contains("p=secret"));
                    format!(r#"{{"zt":1,"url":"{server_direct}"}}"#)
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "secret",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .unwrap();
        assert_eq!(result.url, direct);
        assert_eq!(result.file_name, "工具.apk");
        assert!(!serde_json::to_string(&result).unwrap().contains("secret"));
        server.join().unwrap();
    }

    #[test]
    fn test_classic_legacy_flow_uses_dynamic_ajax_extra_fields_and_selected_user_agent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = if index == 0 {
                    assert!(request
                        .to_ascii_lowercase()
                        .contains("user-agent: parity-desktop/1.0"));
                    r#"<title>经典工具.apk - 蓝奏云</title>
                    <script>
                      var sigv='sig-legacy'; var wk='web-key'; var sv='signs-value';
                      $.ajax({
                        url:'/ajax.php',
                        data:{action:'downprocess',sign:sigv,websignkey:wk,signs:sv,websign:'web',kd:'1',ves:'2'}
                      });
                    </script>"#
                        .to_owned()
                } else {
                    assert!(request.starts_with("POST /ajax.php "));
                    assert!(request
                        .to_ascii_lowercase()
                        .contains("user-agent: parity-desktop/1.0"));
                    let request_body = request
                        .split_once("\r\n\r\n")
                        .map(|(_, body)| body)
                        .unwrap_or_default();
                    for field in [
                        "action=downprocess",
                        "sign=sig-legacy",
                        "websignkey=web-key",
                        "signs=signs-value",
                        "websign=web",
                        "kd=1",
                        "ves=2",
                    ] {
                        assert!(
                            request_body.contains(field),
                            "missing {field}: {request_body}"
                        );
                    }
                    format!(r#"{{"zt":1,"url":"{server_origin}/file/classic.apk"}}"#)
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/classic"),
            "",
            DirectExchangeDelays::ZERO,
            "Parity-Desktop/1.0",
            None,
        )
        .unwrap();

        assert_eq!(result.url, format!("{origin}/file/classic.apk"));
        assert_eq!(result.file_name, "经典工具.apk");
        server.join().unwrap();
    }

    #[test]
    fn test_current_fn_page_posts_wp_sign_form_to_absolute_ajaxfile_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = match index {
                    0 => r#"<title>新结构.apk - 蓝奏云</title>
                        <iframe class="n_downlink" src="/fn?token=frame"></iframe>"#
                        .to_owned(),
                    1 => format!(
                        "var wp_sign='sign-from-wp'; var ajaxdata='guard'; var kdns=1; \
                         if (typeof(killdns)=='undefined'){{ var kdns = 0; }} \
                         var domain1='{server_origin}/ajaxfile.php?file=315614084';"
                    ),
                    _ => {
                        assert!(
                            request.starts_with("POST /ajaxfile.php?file=315614084 "),
                            "unexpected request: {request}"
                        );
                        let request_body = request
                            .split_once("\r\n\r\n")
                            .map(|(_, body)| body)
                            .unwrap_or_default();
                        for field in [
                            "action=downprocess",
                            "sign=sign-from-wp",
                            "websignkey=guard",
                            "signs=guard",
                            "websign=2",
                            "kd=1",
                            "ves=1",
                        ] {
                            assert!(
                                request_body.contains(field),
                                "missing {field}: {request_body}"
                            );
                        }
                        format!(r#"{{"zt":1,"url":"{server_origin}/file/new.apk"}}"#)
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/new-share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .unwrap();

        assert_eq!(result.url, format!("{origin}/file/new.apk"));
        assert_eq!(result.file_name, "新结构.apk");
        server.join().unwrap();
    }

    #[test]
    fn test_question_mark_direct_response_runs_secondary_verification_page_generically() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = match index {
                    0 => r#"<title>二次验证.apk - 蓝奏云</title><script>var ajaxdata='legacy-sign';</script>"#
                        .to_owned(),
                    1 => {
                        assert!(request.starts_with("POST /ajaxm.php "));
                        format!(r#"{{"zt":1,"dom":"{server_origin}","url":"?token=secondary"}}"#)
                    }
                    2 => {
                        assert!(request.starts_with("GET /file/?token=secondary "));
                        r#"<script>var data={'file':'file-id','sign':'verify-sign','url':'ajax.php'};</script>"#
                            .to_owned()
                    }
                    _ => {
                        assert!(request.starts_with("POST /file/ajax.php "));
                        let request_body = request
                            .split_once("\r\n\r\n")
                            .map(|(_, body)| body)
                            .unwrap_or_default();
                        assert!(request_body.contains("file=file-id"));
                        assert!(request_body.contains("sign=verify-sign"));
                        assert!(request_body.contains("el=2"));
                        format!(r#"{{"zt":1,"url":"{server_origin}/file/final.apk"}}"#)
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/secondary"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .unwrap();

        assert_eq!(result.url, format!("{origin}/file/final.apk"));
        assert_eq!(result.file_name, "二次验证.apk");
        server.join().unwrap();
    }

    #[test]
    fn test_secondary_verification_challenge_reports_verification_required_with_page_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = match index {
                    0 => r#"<title>二次验证.apk - 蓝奏云</title><script>var ajaxdata='legacy-sign';</script>"#
                        .to_owned(),
                    1 => {
                        assert!(request.starts_with("POST /ajaxm.php "));
                        format!(r#"{{"zt":1,"dom":"{server_origin}","url":"?token=secondary"}}"#)
                    }
                    _ => {
                        assert!(request.starts_with("GET /file/?token=secondary "));
                        CHALLENGE_PAGE.to_owned()
                    }
                };
                respond(&mut stream, &body);
            }
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/secondary"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        );

        assert!(
            result.is_err(),
            "the secondary slider shell must not resolve"
        );
        let error = result.err().unwrap();
        assert_eq!(error.code, "verification_required");
        assert_eq!(
            challenge_url(&error),
            format!("{origin}/file/?token=secondary")
        );
        assert!(!error.retriable);
        server.join().unwrap();
    }

    #[test]
    fn test_direct_exchange_delays_match_latest_lanzoumax_contract() {
        let delays = DirectExchangeDelays::production();
        assert_eq!(delays.initial, Duration::from_millis(1_900));
        assert_eq!(delays.retry, Duration::from_millis(250));
    }

    #[test]
    fn test_pending_direct_exchange_retries_same_session_endpoint_form_and_referer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            let mut first_post = String::new();
            for index in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let (body, extra_headers) = match index {
                    0 => (
                        format!(
                            r#"<title>工具.apk - 蓝奏云</title><script>var vkjxld='{server_origin}/file/bootstrap?';var hyggid='token';</script>"#
                        ),
                        "",
                    ),
                    1 => (
                        r#"<script>var data={'file':'file-id','sign':'sign-id','url':'ajax.php'};</script>"#
                            .to_owned(),
                        "Set-Cookie: verify=kept; Path=/\r\n",
                    ),
                    2 => {
                        assert!(
                            request.starts_with("POST /file/ajax.php "),
                            "unexpected request: {request}"
                        );
                        assert!(request.to_ascii_lowercase().contains("referer: "));
                        assert!(request.contains("el=2"));
                        assert!(request.contains("file=file-id"));
                        assert!(request.contains("sign=sign-id"));
                        assert!(request.to_ascii_lowercase().contains("verify=kept"));
                        first_post = request;
                        (
                            r#"{"zt":0,"inf":"处理中"}"#.to_owned(),
                            "Set-Cookie: exchange=kept; Path=/\r\n",
                        )
                    }
                    _ => {
                        let request_body = request
                            .split_once("\r\n\r\n")
                            .map(|(_, body)| body)
                            .unwrap_or_default();
                        let first_body = first_post
                            .split_once("\r\n\r\n")
                            .map(|(_, body)| body)
                            .unwrap_or_default();
                        assert_eq!(request_body, first_body);
                        let lower = request.to_ascii_lowercase();
                        assert!(lower.contains("verify=kept"));
                        assert!(lower.contains("exchange=kept"));
                        assert_eq!(
                            request
                                .lines()
                                .find(|line| line.to_ascii_lowercase().starts_with("referer:")),
                            first_post.lines().find(|line| {
                                line.to_ascii_lowercase().starts_with("referer:")
                            })
                        );
                        (
                            format!(r#"{{"zt":1,"url":"{server_origin}/file/app.apk"}}"#),
                            "",
                        )
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let transport = LibraryTransport::for_test(origin.clone()).unwrap();

        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .unwrap();

        assert_eq!(result.url, format!("{origin}/file/app.apk"));
        server.join().unwrap();
    }

    #[test]
    fn test_terminal_direct_exchange_does_not_use_short_retry() {
        let terminal: Value = serde_json::from_str(r#"{"zt":0,"inf":"密码错误"}"#).unwrap();
        let pending: Value = serde_json::from_str(r#"{"zt":0,"inf":"处理中"}"#).unwrap();
        assert!(!direct_exchange_pending(&terminal));
        assert!(direct_exchange_pending(&pending));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = match index {
                    0 => format!(
                        r#"<script>var vkjxld='{server_origin}/file/bootstrap?';var hyggid='token';</script>"#
                    ),
                    1 => r#"<script>var data={'file':'file-id','sign':'sign-id','url':'ajax.php'};</script>"#
                        .to_owned(),
                    _ => {
                        assert!(request.starts_with("POST /file/ajax.php "));
                        r#"{"zt":0,"inf":"密码错误"}"#.to_owned()
                    }
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(150);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok(_) => panic!("terminal exchange unexpectedly used the short retry"),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("unexpected listener error: {error}"),
                }
            }
        });
        let transport = LibraryTransport::for_test(origin.clone()).unwrap();

        let error = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .unwrap_err();

        assert_eq!(error.code, "password_required");
        assert_eq!(error.message, "分享需要正确的访问码");
        assert!(!error.retriable);
        server.join().unwrap();
    }

    #[test]
    fn test_password_page_and_json_use_stable_password_required_error() {
        let data: Value = serde_json::from_str(r#"{"zt":0,"inf":"密码不正确"}"#).unwrap();
        let error = direct_exchange_error(&data);
        assert_eq!(error.code, "password_required");
        assert_eq!(error.message, "分享需要正确的访问码");
        assert!(!error.retriable);

        let error = missing_signature_error(
            r#"<form><input type="password" name="pwd"><p>请输入访问密码</p></form>"#,
        );
        assert_eq!(error.code, "password_required");
        assert_eq!(error.message, "分享需要正确的访问码");
    }

    #[test]
    fn test_cancelled_share_is_terminal_and_not_hidden_by_access_code_sanitizer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            let body = "<html><main>文件 已取消分享，无法访问</main></html>";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        let result = resolve_with_transport(
            "source-one",
            &format!("{origin}/share"),
            "secret",
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            DirectExchangeDelays::ZERO,
            None,
        );
        let error = match result {
            Ok(_) => panic!("cancelled share unexpectedly resolved"),
            Err(error) => error,
        };

        assert_eq!(error.code, "share_cancelled");
        assert_eq!(error.message, "分享已取消");
        assert!(!error.retriable);
        server.join().unwrap();
    }

    #[test]
    fn test_clean_file_name_removes_lanzou_title_suffix() {
        assert_eq!(clean_file_name("工具.apk - 蓝奏云"), "工具.apk");
    }

    #[test]
    fn test_clean_file_name_removes_current_title_suffix_only_at_end() {
        assert_eq!(
            clean_file_name("海狗视频-解版.apk - 蓝奏云网盘"),
            "海狗视频-解版.apk"
        );
        assert_eq!(
            clean_file_name("工具 - 蓝奏云网盘说明.apk - 蓝奏云网盘"),
            "工具 - 蓝奏云网盘说明.apk"
        );
        assert_eq!(
            clean_file_name("工具 - 蓝奏云网盘.apk"),
            "工具 - 蓝奏云网盘.apk"
        );
    }

    #[test]
    fn test_clean_file_name_never_emits_traversal_or_windows_device_names() {
        assert_eq!(clean_file_name(".. - 蓝奏云"), "download.bin");
        assert_eq!(clean_file_name("CON - 蓝奏云"), "_CON");
        assert_eq!(
            clean_file_name("bad\u{1}name?.apk - 蓝奏云"),
            "bad_name_.apk"
        );

        let long = clean_file_name(&format!("{}.apk - 蓝奏云", "测".repeat(100)));
        assert!(long.len() <= 200);
        assert!(long.ends_with(".apk"));
        crate::validation::safe_filename(&long).unwrap();
    }

    /// Aliyun slider shell served by the fixture: no `arg1`, so the ACW auto-solver cannot help.
    const CHALLENGE_PAGE: &str = concat!(
        "<!DOCTYPE html><html><head><title>验证</title></head><body>",
        "<div id=\"aliyun_waf\"><p>请完成以下操作，验证您是真人</p>",
        "<div class=\"slider captcha\"></div></div></body></html>"
    );

    fn respond(stream: &mut std::net::TcpStream, body: &str) {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }

    fn challenge_url(error: &CoreError) -> String {
        error
            .details
            .as_ref()
            .and_then(|details| details.get("url"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn test_share_page_challenge_reports_verification_required_with_share_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            respond(&mut stream, CHALLENGE_PAGE);
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        );

        assert!(result.is_err(), "a slider shell must not resolve to a link");
        let error = result.err().unwrap();
        assert_eq!(error.code, "verification_required");
        assert_eq!(challenge_url(&error), format!("{origin}/share"));
        assert!(!error.retriable);
        server.join().unwrap();
    }

    #[test]
    fn test_inner_transfer_challenge_reports_verification_required_with_inner_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let share = r#"<title>工具.apk - 蓝奏云</title><a id="downurl" href="/tp/step2">下载</a>"#
            .to_owned();
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                if index == 1 {
                    assert!(request.starts_with("GET /tp/step2 "));
                }
                respond(
                    &mut stream,
                    if index == 0 { &share } else { CHALLENGE_PAGE },
                );
            }
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        );

        assert!(result.is_err(), "the inner slider shell must not resolve");
        let error = result.err().unwrap();
        assert_eq!(error.code, "verification_required");
        assert_eq!(challenge_url(&error), format!("{origin}/tp/step2"));
        server.join().unwrap();
    }

    #[test]
    fn test_bootstrap_challenge_reports_verification_required_with_bootstrap_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let share = format!(
            "<title>工具.apk - 蓝奏云</title><script>var vkjxld=\"{origin}/boot?\";\
             var hyggid=\"t=1\";</script>"
        );
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            // Request 0 is the share page advertising the bootstrap candidates; requests 1.. are
            // the bootstrap candidates themselves, each answered with a slider shell.
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                match index {
                    0 => assert!(
                        request.starts_with("GET /share "),
                        "unexpected request: {request}"
                    ),
                    1 => assert!(
                        request.starts_with("GET /boot?t=1&lanosso2 "),
                        "unexpected request: {request}"
                    ),
                    _ => assert!(
                        request.starts_with("GET /boot?t=1 "),
                        "unexpected request: {request}"
                    ),
                }
                requests.push(request);
                respond(
                    &mut stream,
                    if index == 0 { &share } else { CHALLENGE_PAGE },
                );
            }
            requests
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        );

        assert!(
            result.is_err(),
            "the bootstrap slider shell must not resolve"
        );
        let error = result.err().unwrap();
        assert_eq!(error.code, "verification_required");
        assert!(!error.retriable);
        let requests = server.join().unwrap();
        // The first bootstrap candidate raised the challenge; later candidates cannot mask it.
        let first_target = requests[1].split_whitespace().nth(1).expect("request line");
        assert_eq!(challenge_url(&error), format!("{origin}{first_target}"));
        assert_eq!(challenge_url(&error), format!("{origin}/boot?t=1&lanosso2"));
    }

    #[test]
    fn test_post_challenge_page_reports_verification_required_with_referer_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let share =
            r#"<title>工具.apk - 蓝奏云</title><script>var ajaxdata='legacy-sign';</script>"#
                .to_owned();
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                if index == 1 {
                    assert!(request.starts_with("POST /ajaxm.php "));
                }
                respond(
                    &mut stream,
                    if index == 0 { &share } else { CHALLENGE_PAGE },
                );
            }
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        );

        assert!(result.is_err(), "a slider shell must not be parsed as JSON");
        let error = result.err().unwrap();
        assert_eq!(error.code, "verification_required");
        assert_eq!(challenge_url(&error), format!("{origin}/share"));
        server.join().unwrap();
    }

    #[test]
    fn test_arg1_acw_challenge_is_still_solved_before_any_challenge_check() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = match index {
                    0 => "<script>var arg1='0123456789ABCDEF0123456789ABCDEF01234567';</script>"
                        .to_owned(),
                    1 => {
                        assert!(
                            request.contains("acw_sc__v2=d2c7186598ab1a508a4f6064e4fa746323ab17c6")
                        );
                        r#"<title>工具.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#
                            .to_owned()
                    }
                    _ => {
                        assert!(request.starts_with("POST /ajaxm.php "));
                        format!(r#"{{"zt":1,"url":"{server_origin}/file/app.apk"}}"#)
                    }
                };
                respond(&mut stream, &body);
            }
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let result = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .unwrap();

        assert_eq!(result.url, format!("{origin}/file/app.apk"));
        assert_eq!(result.file_name, "工具.apk");
        server.join().unwrap();
    }

    #[test]
    fn test_verification_required_details_url_survives_generic_envelope() {
        // The CLI (`lanzouyou dispatch`), the MCP server, and the C ABI all serialize the same
        // generic envelope, so the challenge url must survive that boundary unchanged.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            respond(&mut stream, CHALLENGE_PAGE);
        });

        let transport = LibraryTransport::for_test(origin.clone()).unwrap();
        let error = resolve_once(
            &transport,
            &format!("{origin}/share"),
            "",
            DirectExchangeDelays::ZERO,
            ANDROID_USER_AGENT,
            None,
        )
        .expect_err("a slider shell must not resolve to a link");
        server.join().unwrap();

        let serialized = serde_json::to_string(&crate::error::Envelope::failure(error)).unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(envelope["ok"], false);
        assert!(envelope["data"].is_null());
        assert_eq!(envelope["error"]["code"], "verification_required");
        assert_eq!(envelope["error"]["retriable"], false);
        assert_eq!(
            envelope["error"]["details"]["url"],
            format!("{origin}/share")
        );
        assert!(serialized.contains("\"details\""));
    }
}
