//! Plus v2.0.5 feedback transport and local state.
//! The caller must supply an authenticated GitHub session from secure storage;
//! credentials are never written to feedback state.
use crate::{
    error::{CoreError, CoreResult},
    library::{atomic_write, validate_absolute_path},
};
use once_cell::sync::Lazy;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};

const SUBMIT_URL: &str = "https://lanzoumarket.nkbr.cc/api/v1/feedback";
const HISTORY_URL: &str =
    "https://raw.githubusercontent.com/nekobyran/lanzouplus-feedback/main/feedback.json";
static STATE_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackIdentity {
    #[default]
    Device,
    Github,
}

#[derive(Clone, Deserialize)]
pub struct FeedbackGithubSession {
    login: String,
    bearer: String,
}

#[derive(Clone, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum FeedbackAction {
    Identity {
        storage_root: String,
    },
    Submit {
        storage_root: String,
        content: String,
        #[serde(default)]
        identity: FeedbackIdentity,
        #[serde(default)]
        github_session: Option<FeedbackGithubSession>,
        #[cfg(test)]
        #[serde(default)]
        test_origin: String,
    },
    History {
        storage_root: String,
        #[cfg(test)]
        #[serde(default)]
        test_origin: String,
    },
}

// The host obtains the bearer from its shared secure provider for one request.
// This module does not retain or persist it.
pub fn execute(action: FeedbackAction) -> CoreResult<Value> {
    let _guard = STATE_LOCK.lock().unwrap();
    match action {
        FeedbackAction::Identity { storage_root } => {
            let mut state = State::load(&storage_root)?;
            state.ensure_device()?;
            Ok(json!({"deviceCode":state.device, "submittedToday":state.submitted_day == today()}))
        }
        FeedbackAction::Submit {
            storage_root,
            content,
            identity,
            github_session,
            #[cfg(test)]
            test_origin,
        } => {
            let mut state = State::load(&storage_root)?;
            state.ensure_device()?;
            let content = valid_content(&content)?;
            let session = match identity {
                FeedbackIdentity::Device => None,
                FeedbackIdentity::Github => Some(
                    github_session
                        .as_ref()
                        .filter(|session| !session.login.is_empty() && !session.bearer.is_empty())
                        .ok_or_else(|| {
                            CoreError::new(
                                "github_login_required",
                                "GitHub 登录已失效，请重新登录或选择以设备码提交",
                                false,
                            )
                        })?,
                ),
            };
            let client = client()?;
            let url = {
                #[cfg(test)]
                {
                    if !test_origin.is_empty() {
                        format!("{test_origin}/api/v1/feedback")
                    } else {
                        SUBMIT_URL.to_owned()
                    }
                }
                #[cfg(not(test))]
                {
                    SUBMIT_URL.to_owned()
                }
            };
            let mut request = client
                .post(url)
                .json(&json!({"content":content,"deviceCode":state.device}));
            if let Some(session) = session {
                request = request.bearer_auth(&session.bearer);
            }
            let response = request.send().map_err(CoreError::from_reqwest)?;
            let status = response.status().as_u16();
            let body = read_json(response, 256 * 1024)?;
            if status != 201 {
                let code = body["error"]["code"].as_str().unwrap_or("");
                if code == "feedback_daily_limit" {
                    state.submitted_day = today();
                    state.save()?;
                }
                return Err(match code {
                    "github_identity_invalid" => CoreError::new(
                        "github_identity_invalid",
                        "GitHub 身份已失效，请重新登录或选择以设备码提交",
                        false,
                    ),
                    "feedback_daily_limit" => CoreError::new(
                        "feedback_daily_limit",
                        "今天已提交过反馈，请在明天 00:00 后重试",
                        false,
                    ),
                    "invalid_content" => {
                        CoreError::new("invalid_content", "反馈内容需为 1–2000 字", false)
                    }
                    _ => CoreError::new(
                        "feedback_remote_error",
                        "反馈服务暂时不可用，请稍后重试",
                        status >= 500,
                    ),
                });
            }
            let id = required_text(&body, "id")?;
            let created = required_text(&body, "createdAt")?;
            parse_date(created)?;
            if !matches!(body["status"].as_str(), Some("new" | "read" | "done")) {
                return Err(CoreError::parse("反馈状态无效"));
            }
            let echoed = valid_content(required_text(&body, "content")?)?;
            let identity = match session {
                Some(session) => json!({"kind":"github","value":session.login}),
                None => json!({"kind":"device","value":state.device}),
            };
            let pending = json!({"id":id,"content":echoed,"identity":identity,"status":"new","createdAt":created,"readAt":null,"doneAt":null,"updatedAt":created});
            state.pending.retain(|entry| entry["id"] != id);
            state.pending.push(pending);
            state.submitted_day = today();
            // A remote success must never be reported as a failed submission.
            let _ = state.save();
            Ok(body)
        }
        FeedbackAction::History {
            storage_root,
            #[cfg(test)]
            test_origin,
        } => {
            let mut state = State::load(&storage_root)?;
            let url = {
                #[cfg(test)]
                {
                    if !test_origin.is_empty() {
                        format!("{test_origin}/feedback.json")
                    } else {
                        HISTORY_URL.to_owned()
                    }
                }
                #[cfg(not(test))]
                {
                    HISTORY_URL.to_owned()
                }
            };
            let fetched = client()?.get(url).send().map_err(CoreError::from_reqwest).and_then(|response| {
                if response.status().as_u16() == 404 { return Ok(json!({"schema":1,"version":1,"updatedAt":"1970-01-01T00:00:00Z","entries":[]})); }
                if !response.status().is_success() { return Err(CoreError::remote("反馈历史读取失败", true)); }
                let body = read_json(response, 2 * 1024 * 1024)?;
                validate_history(&body)?;
                Ok(body)
            });
            let (history, cached, mut warning) = match fetched {
                Ok(value) => {
                    state.history = Some(value.clone());
                    (value, false, String::new())
                }
                Err(error) => match state.history.clone() {
                    Some(value) => {
                        validate_history(&value)?;
                        (
                            value,
                            true,
                            format!("刷新失败，显示上次缓存：{}", error.message),
                        )
                    }
                    None if !state.pending.is_empty() => (
                        json!({"schema":1,"version":1,"updatedAt":"1970-01-01T00:00:00Z","entries":[]}),
                        true,
                        "无法读取公开记录，显示本机刚提交的内容".to_owned(),
                    ),
                    None => return Err(error),
                },
            };
            let mut entries = history["entries"].as_array().cloned().unwrap();
            let ids: BTreeSet<String> = entries
                .iter()
                .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
                .collect();
            state
                .pending
                .retain(|entry| !ids.contains(entry["id"].as_str().unwrap_or("")));
            if !state.pending.is_empty() {
                entries.extend(state.pending.iter().cloned());
                if !warning.is_empty() {
                    warning.push('；');
                }
                warning.push_str("静态仓库尚未发布，显示本机刚提交的记录");
            }
            entries.sort_by(|a, b| {
                parse_date(b["createdAt"].as_str().unwrap_or(""))
                    .ok()
                    .cmp(&parse_date(a["createdAt"].as_str().unwrap_or("")).ok())
            });
            state.save()?;
            Ok(
                json!({"entries":entries,"version":history["version"],"cached":cached,"warning":warning}),
            )
        }
    }
}

fn client() -> CoreResult<reqwest::blocking::Client> {
    let builder = reqwest::blocking::Client::builder().timeout(Duration::from_secs(15));
    #[cfg(test)]
    let builder = builder.no_proxy();
    builder.build().map_err(CoreError::from_reqwest)
}
fn read_json(response: reqwest::blocking::Response, limit: u64) -> CoreResult<Value> {
    use std::io::Read;
    let mut bytes = Vec::new();
    response
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(CoreError::io)?;
    if bytes.len() as u64 > limit {
        return Err(CoreError::parse("反馈响应过大"));
    }
    serde_json::from_slice(&bytes).map_err(|_| CoreError::parse("反馈响应格式无效"))
}
fn valid_content(value: &str) -> CoreResult<&str> {
    let value = value.trim();
    if value.chars().count() == 0 || value.chars().count() > 2000 {
        return Err(CoreError::new(
            "invalid_content",
            "反馈内容需为 1–2000 字",
            false,
        ));
    }
    Ok(value)
}
fn required_text<'a>(value: &'a Value, name: &str) -> CoreResult<&'a str> {
    value[name]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| CoreError::parse("反馈响应缺少字段"))
}
fn parse_date(value: &str) -> CoreResult<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).map_err(|_| CoreError::parse("反馈时间格式无效"))
}
fn validate_history(value: &Value) -> CoreResult<()> {
    if value["schema"] != 1 || value["version"].as_u64().unwrap_or(0) == 0 {
        return Err(CoreError::parse("反馈历史版本无效"));
    }
    parse_date(required_text(value, "updatedAt")?)?;
    let entries = value["entries"]
        .as_array()
        .ok_or_else(|| CoreError::parse("反馈历史缺少条目"))?;
    let mut ids = BTreeSet::new();
    for entry in entries {
        if !ids.insert(required_text(entry, "id")?) {
            return Err(CoreError::parse("反馈条目重复"));
        }
        valid_content(required_text(entry, "content")?)?;
        if !matches!(entry["status"].as_str(), Some("new" | "read" | "done")) {
            return Err(CoreError::parse("反馈状态无效"));
        }
        if !matches!(
            entry["identity"]["kind"].as_str(),
            Some("device" | "github")
        ) {
            return Err(CoreError::parse("反馈身份无效"));
        }
        required_text(&entry["identity"], "value")?;
        parse_date(required_text(entry, "createdAt")?)?;
        parse_date(required_text(entry, "updatedAt")?)?;
        for field in ["readAt", "doneAt"] {
            if let Some(value) = entry[field].as_str() {
                parse_date(value)?;
            }
        }
    }
    Ok(())
}
fn today() -> String {
    OffsetDateTime::now_utc()
        .to_offset(UtcOffset::from_hms(8, 0, 0).unwrap())
        .date()
        .to_string()
}

struct State {
    path: PathBuf,
    device: String,
    submitted_day: String,
    pending: Vec<Value>,
    history: Option<Value>,
}
impl State {
    fn load(root: &str) -> CoreResult<Self> {
        validate_absolute_path(Path::new(root), "storageRoot")?;
        let path = Path::new(root).join("feedback.json");
        let value = if path.exists() {
            serde_json::from_slice::<Value>(&std::fs::read(&path)?)
                .map_err(|_| CoreError::parse("反馈本地状态无效"))?
        } else {
            json!({})
        };
        Ok(Self {
            path,
            device: value["deviceCode"].as_str().unwrap_or("").to_owned(),
            submitted_day: value["submittedDay"].as_str().unwrap_or("").to_owned(),
            pending: value["pending"].as_array().cloned().unwrap_or_default(),
            history: value
                .get("history")
                .filter(|value| !value.is_null())
                .cloned(),
        })
    }
    fn ensure_device(&mut self) -> CoreResult<()> {
        if self.device.is_empty() {
            let mut bytes = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut bytes);
            bytes[6] = (bytes[6] & 15) | 64;
            bytes[8] = (bytes[8] & 63) | 128;
            self.device=format!("{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",bytes[0],bytes[1],bytes[2],bytes[3],bytes[4],bytes[5],bytes[6],bytes[7],bytes[8],bytes[9],bytes[10],bytes[11],bytes[12],bytes[13],bytes[14],bytes[15]);
            self.save()?;
        }
        Ok(())
    }
    fn save(&self) -> CoreResult<()> {
        let bytes=serde_json::to_vec(&json!({"deviceCode":self.device,"submittedDay":self.submitted_day,"pending":self.pending,"history":self.history})).map_err(|_| CoreError::parse("反馈本地状态序列化失败"))?;
        atomic_write(&self.path, &bytes, false)
    }
}
