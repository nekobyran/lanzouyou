//! GitHub Device Flow. Credentials are returned only to the secure host adapter.
use crate::error::{CoreError, CoreResult};
use once_cell::sync::Lazy;
#[cfg(test)]
use reqwest::Url;
use reqwest::{blocking::Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

// Public OAuth app ID from Plus v2.0.5 github_account_strings.xml; no client secret.
const CLIENT_ID: &str = "Ov23li6GXUVr43k2o5uE";
const VERIFY_URL: &str = "https://github.com/login/device";
static FLOWS: Lazy<Mutex<BTreeMap<String, Flow>>> = Lazy::new(|| Mutex::new(BTreeMap::new()));
static FLOW_CLOCK: Lazy<Instant> = Lazy::new(Instant::now);

#[derive(Clone)]
struct Flow {
    device: String,
    client_id: String,
    origin: String,
    interval: u64,
    next: u64,
    expires: u64,
}

#[derive(Clone, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GithubAccountAction {
    Begin {
        #[cfg(test)]
        #[serde(default)]
        client_id: Option<String>,
        #[cfg(test)]
        #[serde(default)]
        test_origin: Option<String>,
        #[cfg(test)]
        #[serde(default)]
        test_now_ms: Option<u64>,
    },
    Poll {
        flow_id: String,
        #[cfg(test)]
        #[serde(default)]
        test_now_ms: Option<u64>,
    },
    Cancel {
        flow_id: String,
    },
    Refresh {
        expected_login: String,
        refresh_token: String,
        #[cfg(test)]
        #[serde(default)]
        client_id: Option<String>,
        #[cfg(test)]
        #[serde(default)]
        test_origin: Option<String>,
    },
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn flow_now_ms() -> u64 {
    FLOW_CLOCK.elapsed().as_millis() as u64
}
fn client() -> CoreResult<Client> {
    Client::builder()
        .user_agent("LanzouPlus-GitHub-DeviceFlow")
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(CoreError::from_reqwest)
}
fn oauth_error() -> CoreError {
    CoreError::new("github_oauth_failed", "GitHub 授权失败，请重新登录", false)
}
fn post(client: &Client, origin: &str, path: &str, form: &[(&str, &str)]) -> CoreResult<Value> {
    let res = client
        .post(format!("{origin}{path}"))
        .header("Accept", "application/json")
        .form(form)
        .send()
        .map_err(CoreError::from_reqwest)?;
    if !res.status().is_success() {
        return Err(oauth_error());
    }
    res.json().map_err(|_| oauth_error())
}
fn profile(client: &Client, api: &str, bearer: &str) -> CoreResult<Value> {
    let res = client
        .get(format!("{api}/user"))
        .header("User-Agent", "LanzouPlus-GitHub-DeviceFlow")
        .header("Accept", "application/vnd.github+json")
        .bearer_auth(bearer)
        .send()
        .map_err(CoreError::from_reqwest)?;
    if !res.status().is_success() {
        return Err(oauth_error());
    }
    let user: Value = res.json().map_err(|_| oauth_error())?;
    let login = user["login"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(oauth_error)?;
    Ok(
        json!({"login":login,"avatarUrl":user["avatar_url"].as_str().unwrap_or(""),"profileUrl":user["html_url"].as_str().unwrap_or("")}),
    )
}
fn authorized(
    client: &Client,
    api: &str,
    grant: Value,
    expected: Option<&str>,
) -> CoreResult<Value> {
    let access = grant["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(oauth_error)?;
    if !grant["token_type"]
        .as_str()
        .unwrap_or("")
        .eq_ignore_ascii_case("bearer")
    {
        return Err(oauth_error());
    }
    let user = profile(client, api, access)?;
    if expected.is_some_and(|login| {
        !user["login"]
            .as_str()
            .unwrap_or("")
            .eq_ignore_ascii_case(login)
    }) {
        return Err(oauth_error());
    }
    let now = now_ms();
    let expiry = |field: &str| {
        grant[field]
            .as_u64()
            .map(|v| now.saturating_add(v.saturating_mul(1000)))
            .unwrap_or(0)
    };
    Ok(
        json!({"status":"authorized","profile":user,"session":{"accessToken":access,"refreshToken":grant["refresh_token"].as_str().unwrap_or(""),"expiresAt":expiry("expires_in"),"refreshExpiresAt":expiry("refresh_token_expires_in")}}),
    )
}

#[cfg(test)]
fn validated_test_origin(value: Option<String>) -> CoreResult<String> {
    match value {
        None => Ok("https://github.com".into()),
        Some(value) => {
            let url = Url::parse(&value).map_err(|_| oauth_error())?;
            if url.scheme() != "http"
                || url.host_str() != Some("127.0.0.1")
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(oauth_error());
            }
            Ok(value.trim_end_matches('/').to_owned())
        }
    }
}
fn api_origin(origin: &str) -> &str {
    if origin == "https://github.com" {
        "https://api.github.com"
    } else {
        origin
    }
}

pub fn execute(action: GithubAccountAction) -> CoreResult<Value> {
    match action {
        GithubAccountAction::Begin {
            #[cfg(test)]
            client_id,
            #[cfg(test)]
            test_origin,
            #[cfg(test)]
            test_now_ms,
        } => {
            #[cfg(test)]
            let id = client_id.unwrap_or_else(|| CLIENT_ID.into());
            #[cfg(not(test))]
            let id = CLIENT_ID.to_owned();
            #[cfg(test)]
            let origin = validated_test_origin(test_origin)?;
            #[cfg(not(test))]
            let origin = "https://github.com".to_owned();
            #[cfg(test)]
            let now = test_now_ms.unwrap_or_else(flow_now_ms);
            #[cfg(not(test))]
            let now = flow_now_ms();
            let response = post(
                &client()?,
                &origin,
                "/login/device/code",
                &[("client_id", &id), ("scope", "public_repo")],
            )?;
            let device = response["device_code"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(oauth_error)?;
            let user_code = response["user_code"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(oauth_error)?;
            if response["verification_uri"].as_str() != Some(VERIFY_URL) {
                return Err(oauth_error());
            }
            let expires = response["expires_in"]
                .as_u64()
                .filter(|v| *v > 0)
                .ok_or_else(oauth_error)?;
            let interval = response
                .get("interval")
                .map(|v| v.as_u64().filter(|v| *v > 0).ok_or_else(oauth_error))
                .transpose()?
                .unwrap_or(5)
                .max(5);
            let flow_id = format!("{:032x}", rand::random::<u128>());
            FLOWS.lock().unwrap().insert(
                flow_id.clone(),
                Flow {
                    device: device.to_owned(),
                    client_id: id,
                    origin,
                    interval,
                    next: now.saturating_add(interval.saturating_mul(1000)),
                    expires: now.saturating_add(expires.saturating_mul(1000)),
                },
            );
            Ok(
                json!({"flowId":flow_id,"userCode":user_code,"verificationUri":VERIFY_URL,"intervalSeconds":interval,"expiresIn":expires}),
            )
        }
        GithubAccountAction::Cancel { flow_id } => {
            FLOWS.lock().unwrap().remove(&flow_id);
            Ok(json!({"cancelled":true}))
        }
        GithubAccountAction::Poll {
            flow_id,
            #[cfg(test)]
            test_now_ms,
        } => {
            #[cfg(test)]
            let now = test_now_ms.unwrap_or_else(flow_now_ms);
            #[cfg(not(test))]
            let now = flow_now_ms();
            let flow = FLOWS
                .lock()
                .unwrap()
                .get(&flow_id)
                .cloned()
                .ok_or_else(oauth_error)?;
            if now >= flow.expires {
                FLOWS.lock().unwrap().remove(&flow_id);
                return Err(oauth_error());
            }
            if now < flow.next {
                return Ok(json!({"status":"pending","intervalSeconds":flow.interval}));
            }
            let c = client()?;
            let grant = post(
                &c,
                &flow.origin,
                "/login/oauth/access_token",
                &[
                    ("client_id", &flow.client_id),
                    ("device_code", &flow.device),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
            )?;
            let mut flows = FLOWS.lock().unwrap();
            let current = flows.get_mut(&flow_id).ok_or_else(CoreError::cancelled)?;
            #[cfg(not(test))]
            if flow_now_ms() >= current.expires {
                flows.remove(&flow_id);
                return Err(oauth_error());
            }
            match grant["error"].as_str() {
                Some("authorization_pending") | Some("slow_down") => {
                    if grant["error"] == "slow_down" {
                        current.interval = current
                            .interval
                            .saturating_add(5)
                            .max(grant["interval"].as_u64().unwrap_or(0));
                    }
                    current.next = now.saturating_add(current.interval.saturating_mul(1000));
                    Ok(json!({"status":"pending","intervalSeconds":current.interval}))
                }
                Some(_) => {
                    flows.remove(&flow_id);
                    Err(oauth_error())
                }
                None => {
                    drop(flows);
                    let result = authorized(&c, api_origin(&flow.origin), grant, None);
                    if FLOWS.lock().unwrap().remove(&flow_id).is_none() {
                        return Err(CoreError::cancelled());
                    }
                    result
                }
            }
        }
        GithubAccountAction::Refresh {
            expected_login,
            refresh_token,
            #[cfg(test)]
            client_id,
            #[cfg(test)]
            test_origin,
        } => {
            if expected_login.is_empty() || refresh_token.is_empty() {
                return Err(oauth_error());
            }
            #[cfg(test)]
            let id = client_id.unwrap_or_else(|| CLIENT_ID.into());
            #[cfg(not(test))]
            let id = CLIENT_ID.to_owned();
            #[cfg(test)]
            let origin = validated_test_origin(test_origin)?;
            #[cfg(not(test))]
            let origin = "https://github.com".to_owned();
            let c = client()?;
            let grant = post(
                &c,
                &origin,
                "/login/oauth/access_token",
                &[
                    ("client_id", &id),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh_token),
                ],
            )?;
            if grant["refresh_token"]
                .as_str()
                .filter(|v| !v.is_empty())
                .is_none()
            {
                return Err(oauth_error());
            }
            authorized(&c, api_origin(&origin), grant, Some(&expected_login))
        }
    }
}
