//! First-run "link + UA" connectivity check.
//!
//! Mirrors LanzouPlus `probeBaseOriginHome`: the root page of a Lanzou origin is
//! reachable when the chosen UA gets a 2xx non-challenge document. The probe is
//! deliberately isolated: it keeps no Cookie store, creates no session, and is
//! bounded to a short wall-clock budget.

use std::{
    io::Read,
    time::{Duration, Instant},
};

use reqwest::{
    blocking::Client,
    header::{ACCEPT, ACCEPT_ENCODING, USER_AGENT},
    redirect::Policy,
    Url,
};
use serde::Serialize;
use serde_json::Value;

use crate::error::{CoreError, CoreResult};

use super::{
    html::is_verification_challenge,
    network_profile::UserAgentProfile,
    url::{validate_page_url, SecurityPolicy},
};

/// Hard upper bound for the whole probe, including redirects and body read.
const CONNECTIVITY_TIMEOUT: Duration = Duration::from_secs(8);
const CONNECTIVITY_MAX_BODY: u64 = 512 * 1024;

#[derive(Debug, Serialize)]
pub(crate) struct ConnectivityReport {
    pub origin: String,
    #[serde(rename = "uaPreset")]
    pub ua_preset: &'static str,
    pub available: bool,
    pub challenged: bool,
    #[serde(rename = "latencyMillis")]
    pub latency_millis: u64,
    pub message: String,
}

pub(crate) fn verify_connection(
    origin: &str,
    ua_preset: &str,
    policy: &SecurityPolicy,
) -> CoreResult<Value> {
    let report = probe(origin, ua_preset, policy, CONNECTIVITY_TIMEOUT)?;
    serde_json::to_value(report)
        .map_err(|_| CoreError::new("internal_error", "连接验证结果序列化失败", false))
}

fn probe(
    origin: &str,
    ua_preset: &str,
    policy: &SecurityPolicy,
    timeout: Duration,
) -> CoreResult<ConnectivityReport> {
    let preset = parse_ua_preset(ua_preset)?;
    let url = validate_root_origin(origin, policy)?;
    let started = Instant::now();
    let production = matches!(policy, SecurityPolicy::Production);
    let origin_key = url.origin().ascii_serialization();
    let client = Client::builder()
        .use_rustls_tls()
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            let target = attempt.url();
            let allowed = if production {
                target.scheme() == "https"
                    && target.host_str().is_some_and(super::url::is_lanzou_host)
            } else {
                target.origin().ascii_serialization() == origin_key
            };
            if allowed {
                attempt.follow()
            } else {
                attempt.error("untrusted redirect")
            }
        }))
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
        .map_err(CoreError::from_reqwest)?;
    let request = client
        .get(url.clone())
        .header(USER_AGENT, preset.user_agent())
        .header(ACCEPT, "text/html,application/xhtml+xml")
        .header(ACCEPT_ENCODING, "gzip");
    let response = match request.send() {
        Ok(response) => response,
        Err(error) => {
            return Ok(ConnectivityReport {
                origin: url.origin().ascii_serialization(),
                ua_preset: preset.key_preset(),
                available: false,
                challenged: false,
                latency_millis: elapsed_millis(started),
                message: network_error_message(&error),
            });
        }
    };
    let status = response.status();
    let final_url = response.url().clone();
    if let Err(error) = validate_final_origin(&final_url, &url, policy) {
        return Ok(ConnectivityReport {
            origin: url.origin().ascii_serialization(),
            ua_preset: preset.key_preset(),
            available: false,
            challenged: false,
            latency_millis: elapsed_millis(started),
            message: error.message,
        });
    }
    let mut body = Vec::new();
    if let Err(error) = response.take(CONNECTIVITY_MAX_BODY).read_to_end(&mut body) {
        return Ok(ConnectivityReport {
            origin: url.origin().ascii_serialization(),
            ua_preset: preset.key_preset(),
            available: false,
            challenged: false,
            latency_millis: elapsed_millis(started),
            message: if error.kind() == std::io::ErrorKind::TimedOut {
                "连接超时，请稍后重试".to_owned()
            } else {
                "读取蓝奏首页失败，请检查网络".to_owned()
            },
        });
    }
    let latency_millis = elapsed_millis(started);
    let html = String::from_utf8_lossy(&body);
    if is_verification_challenge(&html) {
        return Ok(ConnectivityReport {
            origin: url.origin().ascii_serialization(),
            ua_preset: preset.key_preset(),
            available: false,
            challenged: true,
            latency_millis,
            message: "检测到滑动验证或 WAF 拦截".to_owned(),
        });
    }
    if !status.is_success() {
        return Ok(ConnectivityReport {
            origin: url.origin().ascii_serialization(),
            ua_preset: preset.key_preset(),
            available: false,
            challenged: false,
            latency_millis,
            message: format!("蓝奏线路返回 HTTP {}", status.as_u16()),
        });
    }
    Ok(ConnectivityReport {
        origin: url.origin().ascii_serialization(),
        ua_preset: preset.key_preset(),
        available: true,
        challenged: false,
        latency_millis,
        message: "连接正常".to_owned(),
    })
}

pub(crate) fn parse_ua_preset(value: &str) -> CoreResult<UserAgentProfile> {
    Ok(match value.trim() {
        "mobileChrome" => UserAgentProfile::MobileChrome,
        "mobileHuawei" => UserAgentProfile::MobileHuawei,
        "desktopChrome" => UserAgentProfile::DesktopChrome,
        "desktopEdge" => UserAgentProfile::DesktopEdge,
        "mobileFirefox" => UserAgentProfile::MobileFirefox,
        _ => return Err(CoreError::invalid("未知 UA 预设")),
    })
}

/// Only `https://<lanzou-root>/` is a valid first-run probe target; share pages,
/// ports, queries and fragments are rejected before any network I/O.
fn validate_root_origin(value: &str, policy: &SecurityPolicy) -> CoreResult<Url> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(CoreError::invalid("origin 不能为空"));
    }
    let url = validate_page_url(trimmed, policy)?;
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(CoreError::invalid("仅允许蓝奏根域"));
    }
    Ok(url)
}

fn validate_final_origin(
    final_url: &Url,
    initial: &Url,
    policy: &SecurityPolicy,
) -> CoreResult<()> {
    let allowed = match policy {
        SecurityPolicy::Production => validate_page_url(final_url.as_str(), policy).is_ok(),
        #[cfg(test)]
        SecurityPolicy::Test { .. } => {
            final_url.scheme() == initial.scheme()
                && final_url.host_str() == initial.host_str()
                && final_url.port_or_known_default() == initial.port_or_known_default()
        }
    };
    if allowed {
        Ok(())
    } else {
        Err(CoreError::remote("蓝奏线路跳转到了非可信地址", false))
    }
}

fn network_error_message(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "连接超时，请稍后重试".to_owned()
    } else if error.is_connect() {
        "无法连接蓝奏线路，请检查网络".to_owned()
    } else {
        "网络请求失败，请稍后重试".to_owned()
    }
}

fn elapsed_millis(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

impl UserAgentProfile {
    /// Stable camelCase name exposed by the command contract.
    fn key_preset(self) -> &'static str {
        match self {
            Self::MobileChrome => "mobileChrome",
            Self::MobileHuawei => "mobileHuawei",
            Self::DesktopChrome => "desktopChrome",
            Self::DesktopEdge => "desktopEdge",
            Self::MobileFirefox => "mobileFirefox",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    use super::*;

    fn serve(status: &'static str, body: &'static str) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        (origin, handle)
    }

    fn test_policy(origin: &str) -> SecurityPolicy {
        SecurityPolicy::Test {
            origin: origin.to_owned(),
        }
    }

    #[test]
    fn test_verify_connection_reports_available_for_plain_lanzou_home() {
        let (origin, server) = serve("200 OK", "<html><title>蓝奏云</title></html>");
        let report = probe(
            &origin,
            "mobileChrome",
            &test_policy(&origin),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(report.available);
        assert!(!report.challenged);
        assert_eq!(report.ua_preset, "mobileChrome");
        assert_eq!(report.message, "连接正常");
        server.join().unwrap();
    }

    #[test]
    fn test_verify_connection_reports_waf_challenge() {
        let (origin, server) = serve(
            "200 OK",
            r#"<html><body class="nc_1_n1z">请完成滑动验证</body></html>"#,
        );
        let report = probe(
            &origin,
            "desktopEdge",
            &test_policy(&origin),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(!report.available);
        assert!(report.challenged);
        assert_eq!(report.ua_preset, "desktopEdge");
        server.join().unwrap();
    }

    #[test]
    fn test_verify_connection_bounds_slow_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            thread::sleep(Duration::from_millis(900));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        });
        let started = Instant::now();
        let report = probe(
            &origin,
            "mobileFirefox",
            &test_policy(&origin),
            Duration::from_millis(250),
        )
        .unwrap();
        assert!(!report.available);
        assert!(!report.challenged);
        assert!(report.message.contains("超时"));
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = server.join();
    }

    #[test]
    fn test_verify_connection_rejects_non_lanzou_origin_and_unknown_preset() {
        let error = verify_connection(
            "https://www.lanzoux.com/b123",
            "mobileChrome",
            &SecurityPolicy::Production,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_argument");

        for origin in ["http://www.lanzoux.com", "https://example.com/"] {
            let error = verify_connection(origin, "mobileChrome", &SecurityPolicy::Production)
                .unwrap_err();
            assert_eq!(error.code, "invalid_argument", "accepted origin: {origin}");
        }

        let error = verify_connection(
            "https://www.lanzoux.com",
            "mobileSafari",
            &SecurityPolicy::Production,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_argument");
        assert_eq!(parse_ua_preset("desktopChrome").unwrap(), UserAgentProfile::DesktopChrome);
    }
}
