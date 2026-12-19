//! Multi-account premium-cloud save for one share.
//!
//! Every account that should receive the share is supplied explicitly as a plan
//! (display name + appToken + device uuid). Nothing here reads or writes the
//! process-wide premium session, so saving to account B can never be redirected
//! through whichever account happens to be "current".

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::client::{PremiumHttpClient, DESKTOP_USER_AGENT};
use crate::error::{CoreError, CoreResult};
use crate::operation::OperationHandle;

const MAX_REDIRECTS: usize = 5;
const MAX_AUTH_BODY_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavePlan {
    #[serde(default)]
    pub requests: Vec<SaveRequest>,
    #[serde(default)]
    pub accounts: Vec<SaveAccount>,
    /// Units already finished in an earlier run, as request-key/account pairs.
    #[serde(default)]
    pub completed: Vec<SavePair>,
    /// `0` selects a device-adaptive worker count.
    #[serde(default)]
    pub parallelism: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveRequest {
    pub key: String,
    #[serde(default)]
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveAccount {
    /// Display identity for reporting only; never a credential.
    pub account: String,
    pub token: String,
    #[serde(default)]
    pub uuid: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SavePair {
    pub key: String,
    pub account: String,
}

/// Resolves the one-time transfer authorization for a share entry point.
pub(crate) trait AuthResolver: Sync {
    fn resolve(&self, url: &str, password: &str) -> CoreResult<String>;
}

/// Production resolver: read `auth` from the share URL, its redirects, or its body.
pub(crate) struct OfficialAuthResolver {
    client: Client,
}

impl OfficialAuthResolver {
    pub(crate) fn new() -> CoreResult<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(CoreError::from_reqwest)?;
        Ok(Self { client })
    }
}

impl AuthResolver for OfficialAuthResolver {
    fn resolve(&self, url: &str, password: &str) -> CoreResult<String> {
        // An entry that already carries a real authorization (for example a
        // `/?auth=1-...` share URL) is used directly; no metadata walk, no
        // guessing of a different authorization.
        if let Some(auth) = auth_in(url, password) {
            return Ok(auth);
        }
        let entry = save_bridge_entry(url, password)?;
        let mut current = reqwest::Url::parse(&entry)
            .map_err(|_| CoreError::invalid("保存入口不是有效的分享地址"))?;
        if let Some(auth) = auth_in(current.as_str(), password) {
            return Ok(auth);
        }
        self.follow_to_auth(&mut current, password)
    }
}

impl OfficialAuthResolver {
    /// Walks an entry URL through redirects and response bodies looking for the
    /// `auth` value that authorizes the transfer.
    fn follow_to_auth(&self, current: &mut reqwest::Url, password: &str) -> CoreResult<String> {
        for _ in 0..MAX_REDIRECTS {
            let response = self
                .client
                .get(current.clone())
                .header(reqwest::header::USER_AGENT, DESKTOP_USER_AGENT)
                .send()
                .map_err(CoreError::from_reqwest)?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| CoreError::parse("保存入口重定向缺少地址"))?;
                *current = current
                    .join(location)
                    .map_err(|_| CoreError::parse("保存入口重定向地址无效"))?;
                if let Some(auth) = auth_in(current.as_str(), password) {
                    return Ok(auth);
                }
                continue;
            }
            if !response.status().is_success() {
                return Err(CoreError::remote(
                    format!("保存入口暂不可用 (HTTP {})", response.status().as_u16()),
                    false,
                ));
            }
            let body = response.text().map_err(CoreError::from_reqwest)?;
            if body.len() > MAX_AUTH_BODY_BYTES {
                return Err(CoreError::parse("保存入口响应过大"));
            }
            if let Some(auth) = auth_in(&body, password) {
                return Ok(auth);
            }
            // A successful page that carries no auth is terminal: re-requesting
            // the same URL cannot change the result.
            return Err(CoreError::parse(
                "未能从保存入口取得授权信息，请刷新源后重试",
            ));
        }
        Err(CoreError::parse(
            "未能从保存入口取得授权信息，请刷新源后重试",
        ))
    }
}

/// `https://api.ilanzou.com/unproved/pd/url...` is itself the save bridge, so it
/// must be followed directly instead of being re-resolved as a share page.
fn is_direct_save_bridge(value: &str) -> bool {
    reqwest::Url::parse(value).ok().is_some_and(|url| {
        url.host_str() == Some("api.ilanzou.com") && url.path().starts_with("/unproved/pd/url")
    })
}

/// Chooses the URL whose redirect chain yields the transfer `auth`.
///
/// - A direct `pd/url` bridge is followed as-is.
/// - A premium `ilanzou.com/s/` share only accepts an authorization it actually
///   exposes; the URL is followed as-is and nothing is guessed.
/// - Any other (ordinary 蓝奏) share has no auth of its own: its real save entry
///   is read from the share metadata through the existing password flow.
fn save_bridge_entry(url: &str, password: &str) -> CoreResult<String> {
    if is_direct_save_bridge(url) || crate::library::is_premium_share(url) {
        return Ok(url.to_owned());
    }
    crate::library::ordinary_save_entry(url, password)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Strips a `1-` prefix and rejects values that clearly are not a token.
fn clean_auth(raw: &str) -> Option<String> {
    let decoded = percent_decode(raw.trim());
    let value = decoded.strip_prefix("1-").unwrap_or(&decoded).to_owned();
    if value.len() < 4 || value.len() > 2048 || value.contains('\n') || value.contains('\r') {
        None
    } else {
        Some(value)
    }
}

/// Finds an `auth` value in a URL query, a JSON field, or free text.
fn auth_in(text: &str, password: &str) -> Option<String> {
    let normalized = text.replace("\\u0026", "&").replace("&amp;", "&");
    if let Ok(url) = reqwest::Url::parse(&normalized) {
        if let Some((_, value)) = url.query_pairs().find(|(key, _)| key == "auth") {
            if let Some(auth) = clean_auth(&value) {
                return Some(auth);
            }
        }
    }
    for marker in [
        "auth=",
        "\"auth\":\"",
        "\"auth\": \"",
        "'auth':'",
        "'auth': '",
    ] {
        if let Some(index) = normalized.find(marker) {
            let rest = &normalized[index + marker.len()..];
            let end = rest
                .find(|character: char| {
                    character == '&'
                        || character == '#'
                        || character == '"'
                        || character == '\''
                        || character == '\\'
                        || character.is_whitespace()
                })
                .unwrap_or(rest.len());
            if let Some(auth) = clean_auth(&rest[..end]) {
                return Some(auth);
            }
        }
    }
    let _ = password;
    None
}

/// Mirrors `PremiumSaveCoordinator.indicatesCapacity` for official quota errors.
pub(crate) fn indicates_capacity(message: &str) -> bool {
    let value: String = message
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>()
        .to_lowercase();
    if value.is_empty() {
        return false;
    }
    if value.contains("quota")
        && (value.contains("exceed") || value.contains("full") || value.contains("limit"))
    {
        return true;
    }
    if value.contains("nospace")
        || value.contains("insufficientstorage")
        || value.contains("storagefull")
    {
        return true;
    }
    let subject = ["空间", "容量", "存储", "储存"]
        .iter()
        .any(|token| value.contains(token));
    let exhausted = ["不足", "已满", "不够", "超出", "用完", "上限"]
        .iter()
        .any(|token| value.contains(token));
    subject && exhausted
}

/// The official business code carried by a transfer failure, when present.
fn remote_code(error: &CoreError) -> Option<i64> {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("remoteCode"))
        .and_then(Value::as_i64)
}

/// A full account is signalled by the official message text. `remoteCode` is
/// carried for reporting only: the Android client derives `code` from the HTTP
/// status when the body has no `code` field, so a bare `507` is not proof of a
/// business code.
fn is_capacity_error(error: &CoreError) -> bool {
    indicates_capacity(&error.message)
}

struct Unit {
    request: SaveRequest,
    account: SaveAccount,
    completed: bool,
}

fn unit_json(
    request: &SaveRequest,
    account: &SaveAccount,
    state: &str,
    code: i32,
    message: &str,
    retriable: bool,
) -> Value {
    json!({
        "key": request.key,
        "title": request.title,
        "account": account.account,
        "state": state,
        "code": code,
        "message": message,
        "retriable": retriable,
    })
}

fn http_for(account: &SaveAccount) -> CoreResult<PremiumHttpClient> {
    let uuid = account.uuid.trim();
    if account.token.trim().is_empty() {
        return Err(CoreError::invalid("优享账号缺少登录状态，请重新登录该账号"));
    }
    if uuid.is_empty() {
        // Never mint a fresh device id for a stored session: a different uuid
        // would bind the appToken to hardware it was not issued for.
        return Err(CoreError::invalid("优享账号缺少设备标识，请重新登录该账号"));
    }
    PremiumHttpClient::new()?.with_device_uuid(uuid)
}

fn transfer_with(account: &SaveAccount, auth: &str, api_origin: Option<&str>) -> CoreResult<()> {
    #[cfg(test)]
    let http = match api_origin {
        Some(origin) => PremiumHttpClient::for_test(origin.to_owned()),
        None => http_for(account)?,
    };
    #[cfg(not(test))]
    let http = {
        let _ = api_origin;
        http_for(account)?
    };
    http.transfer(&account.token, auth).map(|_| ())
}

fn cancelled_unit(unit: &Unit) -> Value {
    unit_json(
        &unit.request,
        &unit.account,
        "cancelled",
        0,
        "操作已取消",
        true,
    )
}

/// A unit skipped because its account was already found to be full.
fn account_full_unit(unit: &Unit) -> Value {
    unit_json(
        &unit.request,
        &unit.account,
        "account_full",
        0,
        "账号空间不足，未执行保存",
        true,
    )
}

/// Returns the lock owned by `key` in `locks`, creating it on first use so only
/// one thread holds a given key while distinct keys stay independent.
fn named_lock(locks: &Mutex<HashMap<String, Arc<Mutex<()>>>>, key: &str) -> Arc<Mutex<()>> {
    let mut guard = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        guard
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Shared per-run state handed to every worker. Bundling it keeps `run_unit`
/// focused on one unit without threading eight separate references through.
struct Batch<'a> {
    cache: &'a Mutex<HashMap<String, Result<String, CoreError>>>,
    locks: &'a Mutex<HashMap<String, Arc<Mutex<()>>>>,
    account_locks: &'a Mutex<HashMap<String, Arc<Mutex<()>>>>,
    blocked: &'a Mutex<HashSet<String>>,
    resolver: &'a dyn AuthResolver,
    operation: Option<&'a OperationHandle>,
    api_origin: Option<&'a str>,
}

fn run_unit(unit: &Unit, batch: &Batch<'_>) -> Value {
    if unit.completed {
        return unit_json(&unit.request, &unit.account, "skipped", 0, "", false);
    }
    // A full account already failed with a real capacity signal; the remaining
    // units for that account never reach the resolver or the transfer endpoint.
    if batch
        .blocked
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&unit.account.account)
    {
        return account_full_unit(unit);
    }
    if let Some(handle) = batch.operation {
        if handle.check_cancelled().is_err() {
            return cancelled_unit(unit);
        }
    }
    // Serialize resolution per source key: the first account pays for the
    // resolve, later accounts reuse the cached result. The lock is released
    // before the transfer so same-source accounts still transfer concurrently.
    let resolved = {
        let per_key = named_lock(batch.locks, &unit.request.key);
        let _key_guard = per_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = batch
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&unit.request.key)
            .cloned();
        match cached {
            Some(result) => result,
            None => {
                if let Some(handle) = batch.operation {
                    if handle.check_cancelled().is_err() {
                        return cancelled_unit(unit);
                    }
                }
                let result = batch
                    .resolver
                    .resolve(&unit.request.url, &unit.request.password);
                batch
                    .cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(unit.request.key.clone(), result.clone());
                result
            }
        }
    };
    let auth = match resolved {
        Ok(value) => value,
        Err(error) => {
            return unit_json(
                &unit.request,
                &unit.account,
                "failed",
                0,
                &error.message,
                error.retriable,
            );
        }
    };
    // Authorization resolved, but a cancel that arrived while resolving must
    // stop the transfer entirely.
    if let Some(handle) = batch.operation {
        if handle.check_cancelled().is_err() {
            return cancelled_unit(unit);
        }
    }
    // Serialize the transfer per account so a capacity result is observed
    // before the next queued unit for that account is dispatched. Different
    // accounts keep transferring in parallel.
    let account_lock = named_lock(batch.account_locks, &unit.account.account);
    let _account_guard = account_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if batch
        .blocked
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&unit.account.account)
    {
        return account_full_unit(unit);
    }
    // Last send point: while queueing on the per-account lock a cancel may have
    // arrived, so re-check immediately before the transfer.
    if let Some(handle) = batch.operation {
        if handle.check_cancelled().is_err() {
            return cancelled_unit(unit);
        }
    }
    match transfer_with(&unit.account, &auth, batch.api_origin) {
        Ok(()) => unit_json(&unit.request, &unit.account, "saved", 0, "", false),
        Err(error) => {
            let capacity = is_capacity_error(&error);
            if capacity {
                batch
                    .blocked
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(unit.account.account.clone());
            }
            unit_json(
                &unit.request,
                &unit.account,
                if capacity { "capacity" } else { "failed" },
                remote_code(&error).unwrap_or(0) as i32,
                &error.message,
                error.retriable,
            )
        }
    }
}

/// Runs the plan and always returns a per-unit report (failures are data).
pub(crate) fn execute(plan: SavePlan, operation: Option<&OperationHandle>) -> CoreResult<Value> {
    let resolver = OfficialAuthResolver::new()?;
    execute_with(plan, operation, &resolver, None)
}

/// Narrow account-authentication adapter for the generated library shell.
///
/// It signs in through a throwaway client and returns the session material for
/// the caller to persist; the process-wide premium session is never touched, so
/// adding a second account cannot redirect the account already in use.
pub(crate) fn login_once(login_name: &str, login_pwd: &str) -> CoreResult<Value> {
    let name = login_name.trim();
    if name.is_empty() || login_pwd.is_empty() {
        return Err(CoreError::invalid("请输入优享账号和密码"));
    }
    let http = PremiumHttpClient::new()?;
    let token = http.login(name, login_pwd)?;
    let uuid = http.device_uuid()?.to_owned();
    let user = http.get_user_info(&token)?;
    let vip = matches!(user.is_vip.as_ref(), Some(Value::Bool(true)))
        || crate::parser::value_as_i64(user.is_vip.as_ref().unwrap_or(&Value::Null)) == Some(1);
    Ok(json!({
        "account": name,
        "token": token,
        "uuid": uuid,
        "vip": vip,
    }))
}

/// Checks the stored login state of explicit accounts without touching the
/// process-wide session. Each account reports independently.
pub(crate) fn check_accounts(accounts: &[SaveAccount]) -> CoreResult<Value> {
    let mut results = Vec::with_capacity(accounts.len());
    for account in accounts {
        let value = match check_one(account) {
            Ok((vip, account_id)) => json!({
                "account": account.account,
                "valid": true,
                "vip": vip,
                "userId": account_id,
                "message": "",
            }),
            Err(error) => json!({
                "account": account.account,
                "valid": false,
                "vip": false,
                "userId": Value::Null,
                "message": error.message,
                "retriable": error.retriable,
            }),
        };
        results.push(value);
    }
    Ok(json!({ "accounts": results, "total": accounts.len() }))
}

fn check_one(account: &SaveAccount) -> CoreResult<(bool, Value)> {
    if account.token.trim().is_empty() {
        return Err(CoreError::invalid("账号缺少登录状态，请重新登录"));
    }
    let http = http_for(account)?;
    let user = http.get_user_info(account.token.trim())?;
    let account_map = http.get_account_map(account.token.trim())?;
    let vip = matches!(user.is_vip.as_ref(), Some(Value::Bool(true)))
        || user.is_vip.as_ref().and_then(crate::parser::value_as_i64) == Some(1);
    Ok((vip, account_map.user_id.unwrap_or(Value::Null)))
}

fn execute_with(
    plan: SavePlan,
    operation: Option<&OperationHandle>,
    resolver: &dyn AuthResolver,
    api_origin: Option<&str>,
) -> CoreResult<Value> {
    if plan.requests.is_empty() {
        return Err(CoreError::invalid("请先选择要保存的分享或软件源"));
    }
    if plan.accounts.is_empty() {
        return Err(CoreError::invalid("请先添加至少一个蓝奏云优享版账号"));
    }
    // Collapse duplicate requests that share a key. The key identifies one
    // logical source, so two different URLs (or passwords) under the same key
    // are an input conflict rather than two independent save units.
    let mut request_by_key: HashMap<&str, &SaveRequest> = HashMap::new();
    for request in &plan.requests {
        if request.key.trim().is_empty() || request.url.trim().is_empty() {
            return Err(CoreError::invalid("保存任务缺少来源标识或分享地址"));
        }
        match request_by_key.get(request.key.as_str()) {
            Some(existing)
                if existing.url != request.url || existing.password != request.password =>
            {
                return Err(CoreError::invalid(
                    "同一来源标识对应了不同的分享地址或访问码",
                ));
            }
            Some(_) => {}
            None => {
                request_by_key.insert(request.key.as_str(), request);
            }
        }
    }
    for account in &plan.accounts {
        if account.token.trim().is_empty() {
            return Err(CoreError::invalid("优享账号缺少登录状态，请重新登录该账号"));
        }
        if account.account.trim().is_empty() {
            return Err(CoreError::invalid("优享账号缺少显示名称"));
        }
    }
    // One unit per unique (request.key, account.account) pair; a request or an
    // account repeated in the plan never schedules the same transfer twice.
    let mut units = Vec::with_capacity(request_by_key.len() * plan.accounts.len());
    let mut seen_pairs: HashSet<(&str, &str)> = HashSet::new();
    for request in &plan.requests {
        for account in &plan.accounts {
            if !seen_pairs.insert((request.key.as_str(), account.account.as_str())) {
                continue;
            }
            let completed = plan
                .completed
                .iter()
                .any(|pair| pair.key == request.key && pair.account == account.account);
            units.push(Unit {
                request: request.clone(),
                account: account.clone(),
                completed,
            });
        }
    }

    if let Some(handle) = operation {
        handle.set_total_units(units.len());
    }

    let workers = if plan.parallelism == 0 {
        crate::parallelism::network_workers(units.len()).max(1)
    } else {
        plan.parallelism.min(units.len()).max(1)
    };
    let cache: Arc<Mutex<HashMap<String, Result<String, CoreError>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>> = Arc::new(Mutex::new(HashMap::new()));
    let account_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let blocked: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let units = Arc::new(units);
    let next = AtomicUsize::new(0);
    let cancelled = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Value)>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let units = Arc::clone(&units);
            let cache = Arc::clone(&cache);
            let locks = Arc::clone(&locks);
            let account_locks = Arc::clone(&account_locks);
            let blocked = Arc::clone(&blocked);
            let next = &next;
            let cancelled = &cancelled;
            let results = &results;
            scope.spawn(move || loop {
                if cancelled.load(Ordering::Acquire) == 1 {
                    break;
                }
                // A paused operation must stop admitting new units; already
                // dispatched work keeps running. Cancellation exits here.
                if let Some(handle) = operation {
                    if handle.wait_for_transfer().is_err() {
                        cancelled.store(1, Ordering::Release);
                        break;
                    }
                }
                let index = next.fetch_add(1, Ordering::AcqRel);
                if index >= units.len() {
                    break;
                }
                let value = run_unit(
                    &units[index],
                    &Batch {
                        cache: &cache,
                        locks: &locks,
                        account_locks: &account_locks,
                        blocked: &blocked,
                        resolver,
                        operation,
                        api_origin,
                    },
                );
                if let Some(handle) = operation {
                    handle.complete_unit(1);
                }
                results.lock().unwrap().push((index, value));
            });
        }
    });

    let mut collected = results.into_inner().unwrap();
    collected.sort_by_key(|(index, _)| *index);
    let timed_out = cancelled.load(Ordering::Acquire) == 1
        || operation
            .map(|handle| handle.check_cancelled().is_err())
            .unwrap_or(false);

    let mut units_out = Vec::with_capacity(units.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut capacity_accounts: Vec<String> = Vec::new();
    let mut served: Vec<usize> = collected.iter().map(|(index, _)| *index).collect();
    served.sort_unstable();
    for (index, value) in collected {
        match value["state"].as_str() {
            Some("saved") => succeeded += 1,
            Some("capacity") | Some("account_full") => {
                failed += 1;
                let account = value["account"].as_str().unwrap_or_default().to_owned();
                if !capacity_accounts.contains(&account) {
                    capacity_accounts.push(account);
                }
            }
            Some("failed") => failed += 1,
            _ => {}
        }
        units_out.push(value);
        let _ = index;
    }
    for index in 0..units.len() {
        if !served.contains(&index) {
            let unit = &units[index];
            failed += 1;
            units_out.push(unit_json(
                &unit.request,
                &unit.account,
                if timed_out {
                    "cancelled"
                } else {
                    "unscheduled"
                },
                0,
                if timed_out {
                    "操作已取消"
                } else {
                    "任务未执行，可继续"
                },
                true,
            ));
        }
    }

    Ok(json!({
        "total": units.len(),
        "succeeded": succeeded,
        "failed": failed,
        "cancelled": timed_out,
        "capacityAccounts": capacity_accounts,
        "units": units_out,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StaticAuth(String);

    impl AuthResolver for StaticAuth {
        fn resolve(&self, _url: &str, _password: &str) -> CoreResult<String> {
            Ok(self.0.clone())
        }
    }

    fn plan(accounts: &[(&str, &str)]) -> SavePlan {
        SavePlan {
            requests: vec![SaveRequest {
                key: "s1".into(),
                title: "share".into(),
                url: "https://www.ilanzou.com/s/alpha".into(),
                password: String::new(),
            }],
            accounts: accounts
                .iter()
                .map(|(account, token)| SaveAccount {
                    account: (*account).to_owned(),
                    token: (*token).to_owned(),
                    uuid: "synthetic-device".into(),
                })
                .collect(),
            completed: Vec::new(),
            parallelism: 1,
        }
    }

    fn server(responses: Vec<&'static str>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        super::super::client::tests::official_api(responses)
    }

    #[test]
    fn every_selected_account_saves_with_its_own_token() {
        let (base, worker) = server(vec![
            r#"{"code":200,"msg":"ok"}"#,
            r#"{"code":200,"msg":"ok"}"#,
        ]);
        let report = execute_with(
            plan(&[
                ("first@example", "token-one"),
                ("second@example", "token-two"),
            ]),
            None,
            &StaticAuth("auth-value".into()),
            Some(&base),
        )
        .unwrap();
        assert_eq!(report["total"], 2);
        assert_eq!(report["succeeded"], 2);
        assert_eq!(report["failed"], 0);
        let requests = worker.join().unwrap();
        assert!(requests[0].contains("appToken=token-one"));
        assert!(requests[1].contains("appToken=token-two"));
        assert!(requests
            .iter()
            .all(|request| request.contains("/proved/pd/transfer")));
    }

    #[test]
    fn a_full_account_is_reported_as_capacity_without_blocking_the_others() {
        let (base, worker) = server(vec![
            r#"{"code":500,"msg":"存储空间不足"}"#,
            r#"{"code":200,"msg":"ok"}"#,
        ]);
        let report = execute_with(
            plan(&[("full@example", "token-full"), ("ok@example", "token-ok")]),
            None,
            &StaticAuth("auth-value".into()),
            Some(&base),
        )
        .unwrap();
        assert_eq!(report["succeeded"], 1);
        assert_eq!(report["failed"], 1);
        assert_eq!(report["capacityAccounts"][0], "full@example");
        let units = report["units"].as_array().unwrap();
        assert!(units.iter().any(|unit| unit["state"] == "capacity"));
        assert!(units.iter().any(|unit| unit["state"] == "saved"));
        worker.join().unwrap();
    }

    #[test]
    fn a_full_account_stops_its_remaining_units_while_the_other_account_continues() {
        // Ordered single-worker plan: s1/full hits capacity, s1/ok saves,
        // s2/full is skipped without a request, s2/ok saves.
        let (base, worker) = server(vec![
            r#"{"code":507,"msg":"容量已满"}"#,
            r#"{"code":200,"msg":"ok"}"#,
            r#"{"code":200,"msg":"ok"}"#,
        ]);
        let mut plan = plan(&[("full@example", "token-full"), ("ok@example", "token-ok")]);
        let mut second = plan.requests[0].clone();
        second.key = "s2".into();
        second.url = "https://www.ilanzou.com/s/beta".into();
        plan.requests.push(second);
        plan.parallelism = 1;
        let report =
            execute_with(plan, None, &StaticAuth("auth-value".into()), Some(&base)).unwrap();
        assert_eq!(report["total"], 4);
        assert_eq!(report["succeeded"], 2);
        assert_eq!(report["failed"], 2);
        let units = report["units"].as_array().unwrap();
        assert!(units
            .iter()
            .any(|unit| unit["state"] == "capacity" && unit["account"] == "full@example"));
        assert!(units
            .iter()
            .any(|unit| unit["state"] == "account_full" && unit["key"] == "s2"));
        let requests = worker.join().unwrap();
        // The blocked unit never reached the transfer endpoint.
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.contains("appToken=token-full"))
                .count(),
            1
        );
    }

    #[test]
    fn completed_units_are_skipped_so_a_resume_does_not_repeat_them() {
        let (base, worker) = server(vec![r#"{"code":200,"msg":"ok"}"#]);
        let mut plan = plan(&[
            ("done@example", "token-done"),
            ("todo@example", "token-todo"),
        ]);
        plan.completed = vec![SavePair {
            key: "s1".into(),
            account: "done@example".into(),
        }];
        let report =
            execute_with(plan, None, &StaticAuth("auth-value".into()), Some(&base)).unwrap();
        assert_eq!(report["total"], 2);
        assert_eq!(report["succeeded"], 1);
        let units = report["units"].as_array().unwrap();
        assert!(units.iter().any(|unit| unit["state"] == "skipped"));
        let requests = worker.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("appToken=token-todo"));
    }

    #[test]
    fn duplicate_request_account_pairs_schedule_one_unit_each() {
        let (base, worker) = server(vec![r#"{"code":200,"msg":"ok"}"#]);
        let mut plan = plan(&[("only@example", "token-only")]);
        plan.requests.push(plan.requests[0].clone());
        plan.accounts.push(plan.accounts[0].clone());
        let report =
            execute_with(plan, None, &StaticAuth("auth-value".into()), Some(&base)).unwrap();
        assert_eq!(report["total"], 1);
        assert_eq!(report["succeeded"], 1);
        assert_eq!(worker.join().unwrap().len(), 1);
    }

    #[test]
    fn one_key_with_two_different_urls_is_an_input_conflict() {
        let mut plan = plan(&[("only@example", "token-only")]);
        let mut other = plan.requests[0].clone();
        other.url = "https://www.ilanzou.com/s/beta".into();
        plan.requests.push(other);
        let error = execute_with(
            plan,
            None,
            &StaticAuth("auth-value".into()),
            Some("http://127.0.0.1:9"),
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_argument");
    }

    #[test]
    fn stored_token_without_uuid_is_rejected_instead_of_minting_one() {
        let mut plan = plan(&[("only@example", "token-only")]);
        plan.accounts[0].uuid = String::new();
        // api_origin `None` keeps the production `http_for` identity path, which
        // must refuse to invent a device id for a stored session.
        let report = execute_with(plan, None, &StaticAuth("auth-value".into()), None).unwrap();
        assert_eq!(report["failed"], 1);
        let units = report["units"].as_array().unwrap();
        assert_eq!(units[0]["state"], "failed");
        assert!(units[0]["message"].as_str().unwrap().contains("设备标识"));
    }

    #[test]
    fn cancelling_the_operation_stops_remaining_units_and_is_reported() {
        let handle = crate::operation::begin(
            Some("premium-save-cancel"),
            crate::operation::OperationKind::PremiumSave,
        )
        .unwrap()
        .unwrap();
        handle.request_cancel();
        let report = execute_with(
            plan(&[("a@example", "token-a"), ("b@example", "token-b")]),
            Some(&handle),
            &StaticAuth("auth-value".into()),
            Some("http://127.0.0.1:9"),
        )
        .unwrap();
        assert_eq!(report["cancelled"], true);
        assert_eq!(report["succeeded"], 0);
        handle.finish_cancelled();
        crate::operation::forget("premium-save-cancel").unwrap();
    }

    #[test]
    fn auth_is_resolved_once_and_shared_across_accounts() {
        struct Counting(AtomicUsize);
        impl AuthResolver for Counting {
            fn resolve(&self, _url: &str, _password: &str) -> CoreResult<String> {
                self.0.fetch_add(1, Ordering::AcqRel);
                Ok("auth-value".into())
            }
        }
        let (base, worker) = server(vec![
            r#"{"code":200,"msg":"ok"}"#,
            r#"{"code":200,"msg":"ok"}"#,
        ]);
        let counter = Counting(AtomicUsize::new(0));
        execute_with(
            plan(&[("a@example", "token-a"), ("b@example", "token-b")]),
            None,
            &counter,
            Some(&base),
        )
        .unwrap();
        assert_eq!(counter.0.load(Ordering::Acquire), 1);
        worker.join().unwrap();
    }

    /// Controlled resolver that reports when it has entered and blocks until
    /// released, letting tests drive the resolve window deterministically.
    struct Gate {
        state: Mutex<(bool, bool)>,
        cv: std::sync::Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cv: std::sync::Condvar::new(),
            })
        }

        fn wait_until_entered(&self) {
            let mut guard = self.state.lock().unwrap();
            while !guard.0 {
                guard = self.cv.wait(guard).unwrap();
            }
        }

        fn release(&self) {
            let mut guard = self.state.lock().unwrap();
            guard.1 = true;
            self.cv.notify_all();
        }
    }

    impl AuthResolver for Gate {
        fn resolve(&self, _url: &str, _password: &str) -> CoreResult<String> {
            let mut guard = self.state.lock().unwrap();
            guard.0 = true;
            self.cv.notify_all();
            while !guard.1 {
                guard = self.cv.wait(guard).unwrap();
            }
            Ok("auth-value".into())
        }
    }

    #[test]
    fn a_source_resolves_once_while_distinct_sources_resolve_concurrently() {
        #[derive(Default)]
        struct Track {
            calls: AtomicUsize,
            in_flight: AtomicUsize,
            peak: AtomicUsize,
        }
        impl AuthResolver for Track {
            fn resolve(&self, _url: &str, _password: &str) -> CoreResult<String> {
                self.calls.fetch_add(1, Ordering::AcqRel);
                let current = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                self.peak.fetch_max(current, Ordering::AcqRel);
                std::thread::sleep(Duration::from_millis(150));
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
                Ok("auth-value".into())
            }
        }
        let mut plan = plan(&[("a@example", "token-a"), ("b@example", "token-b")]);
        let mut second = plan.requests[0].clone();
        second.key = "s2".into();
        second.url = "https://www.ilanzou.com/s/beta".into();
        plan.requests.push(second);
        plan.parallelism = 4;
        let (base, worker) = server(vec![
            r#"{"code":200,"msg":"ok"}"#,
            r#"{"code":200,"msg":"ok"}"#,
            r#"{"code":200,"msg":"ok"}"#,
            r#"{"code":200,"msg":"ok"}"#,
        ]);
        let resolver = Track::default();
        let report = execute_with(plan, None, &resolver, Some(&base)).unwrap();
        assert_eq!(report["succeeded"], 4);
        // Two source keys over four units: exactly one resolve per key, and the
        // two independent keys resolved while each other was still running.
        assert_eq!(resolver.calls.load(Ordering::Acquire), 2);
        assert!(resolver.peak.load(Ordering::Acquire) >= 2);
        worker.join().unwrap();
    }

    #[test]
    fn cancel_while_resolving_never_transfers() {
        let gate = Gate::new();
        let (base, worker) = server(Vec::new());
        let handle = crate::operation::begin(
            Some("premium-save-resolve-cancel"),
            crate::operation::OperationKind::PremiumSave,
        )
        .unwrap()
        .unwrap();
        let runner = handle.clone();
        let runner_gate = Arc::clone(&gate);
        let runner_base = base.clone();
        let thread = std::thread::spawn(move || {
            execute_with(
                plan(&[("only@example", "token-only")]),
                Some(&runner),
                &*runner_gate,
                Some(&runner_base),
            )
            .unwrap()
        });
        gate.wait_until_entered();
        handle.request_cancel();
        gate.release();
        let report = thread.join().unwrap();
        assert_eq!(report["succeeded"], 0);
        assert!(worker.join().unwrap().is_empty());
        handle.finish_cancelled();
        crate::operation::forget("premium-save-resolve-cancel").unwrap();
    }

    #[test]
    fn cancel_while_waiting_for_the_account_lock_never_sends_the_next_transfer() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let reply = |stream: &mut std::net::TcpStream| {
                let body = "{\"code\":200,\"msg\":\"ok\"}";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            };
            let mut served = 0usize;
            if let Ok((mut stream, _)) = listener.accept() {
                served += 1;
                let mut buffer = [0u8; 8192];
                let _ = stream.read(&mut buffer);
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                reply(&mut stream);
            }
            // Any further connection means a transfer leaked past the cancel.
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        served += 1;
                        let mut buffer = [0u8; 8192];
                        let _ = stream.read(&mut buffer);
                        reply(&mut stream);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            served
        });

        let handle = crate::operation::begin(
            Some("premium-save-account-lock-cancel"),
            crate::operation::OperationKind::PremiumSave,
        )
        .unwrap()
        .unwrap();
        let mut plan = plan(&[("only@example", "token-only")]);
        let mut second = plan.requests[0].clone();
        second.key = "s2".into();
        second.url = "https://www.ilanzou.com/s/beta".into();
        plan.requests.push(second);
        plan.parallelism = 2;

        let runner = handle.clone();
        let runner_base = base.clone();
        let thread = std::thread::spawn(move || {
            execute_with(
                plan,
                Some(&runner),
                &StaticAuth("auth-value".into()),
                Some(&runner_base),
            )
            .unwrap()
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first transfer must start");
        // Give the other worker time to queue on the per-account lock.
        std::thread::sleep(Duration::from_millis(200));
        handle.request_cancel();
        release_tx.send(()).unwrap();

        let report = thread.join().unwrap();
        let served = server.join().unwrap();
        // The in-flight transfer is kept as saved; the queued unit is never sent.
        assert_eq!(report["succeeded"], 1);
        assert_eq!(served, 1);
        handle.finish_cancelled();
        crate::operation::forget("premium-save-account-lock-cancel").unwrap();
    }

    #[test]
    fn pause_holds_new_dispatch_until_resume() {
        let (base, worker) = server(vec![
            r#"{"code":200,"msg":"ok"}"#,
            r#"{"code":200,"msg":"ok"}"#,
        ]);
        let handle = crate::operation::begin(
            Some("premium-save-pause"),
            crate::operation::OperationKind::PremiumSave,
        )
        .unwrap()
        .unwrap();
        handle.pause();
        let runner = handle.clone();
        let runner_base = base.clone();
        let thread = std::thread::spawn(move || {
            execute_with(
                plan(&[("a@example", "token-a"), ("b@example", "token-b")]),
                Some(&runner),
                &StaticAuth("auth-value".into()),
                Some(&runner_base),
            )
            .unwrap()
        });
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(handle.status().completed_units, 0);
        handle.resume();
        let report = thread.join().unwrap();
        assert_eq!(report["succeeded"], 2);
        worker.join().unwrap();
        handle.finish_success();
        crate::operation::forget("premium-save-pause").unwrap();
    }

    #[test]
    fn capacity_messages_match_the_coordinator_predicate() {
        assert!(indicates_capacity("存储空间不足"));
        assert!(indicates_capacity("no space left"));
        assert!(!indicates_capacity("保存成功"));
        assert!(!indicates_capacity("网络请求失败"));
    }

    #[test]
    fn capacity_uses_the_message_predicate_and_remote_code_is_only_reported() {
        // A bare business code is not evidence of capacity: the Android client
        // derives `code` from the HTTP status when the body omits it.
        let coded = CoreError::remote("操作失败", false).with_details(json!({"remoteCode": 507}));
        assert!(!is_capacity_error(&coded));
        assert_eq!(remote_code(&coded), Some(507));
        let full =
            CoreError::remote("个人容量不足", false).with_details(json!({"remoteCode": 507}));
        assert!(is_capacity_error(&full));
    }

    #[test]
    fn auth_extraction_handles_queries_json_and_prefixes() {
        assert_eq!(
            auth_in("https://www.ilanzou.com/s/a?auth=1-abcdefgh", ""),
            Some("abcdefgh".into())
        );
        assert_eq!(
            auth_in("{\"auth\":\"zzzz1111\"}", ""),
            Some("zzzz1111".into())
        );
        assert_eq!(auth_in("no token here", ""), None);
    }

    #[test]
    fn direct_bridge_and_premium_entries_are_followed_without_metadata() {
        // A `pd/url` bridge is the save entry itself; nothing to re-resolve.
        let bridge = "https://api.ilanzou.com/unproved/pd/url?id=1";
        assert!(is_direct_save_bridge(bridge));
        assert_eq!(save_bridge_entry(bridge, "").unwrap(), bridge);
        // A premium share is followed as-is; its auth is never guessed.
        let share = "https://www.ilanzou.com/s/alpha";
        assert_eq!(save_bridge_entry(share, "").unwrap(), share);
    }

    #[test]
    fn an_entry_that_already_carries_auth_is_used_directly() {
        let resolver = OfficialAuthResolver::new().unwrap();
        // No network: the real authorization is present in the entry itself.
        assert_eq!(
            resolver
                .resolve("https://www.ilanzou.com/?auth=1-abcdefgh", "")
                .unwrap(),
            "abcdefgh"
        );
        assert_eq!(
            resolver
                .resolve("https://api.ilanzou.com/x?auth=1-zzzz1111", "")
                .unwrap(),
            "zzzz1111"
        );
    }

    #[test]
    fn pd_url_bridge_redirect_carrying_auth_stops_after_one_request() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // The bridge answers with a 302 whose Location already carries the
            // authorization, so exactly one request is made.
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: /proved/pd/auth?auth=1-abcdefgh\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let resolver = OfficialAuthResolver::new().unwrap();
        let mut current = reqwest::Url::parse(&format!("{base}/unproved/pd/url?id=1")).unwrap();
        let auth = resolver.follow_to_auth(&mut current, "").unwrap();
        assert_eq!(auth, "abcdefgh");
        server.join().unwrap();
    }

    #[test]
    fn pd_url_bridge_follows_an_unauthenticated_redirect_into_the_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // First hop: a redirect that does not itself carry the auth.
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: /proved/pd/auth\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            // Second hop: the page body carries the authorization.
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let body = "{\"auth\":\"1-abcdefgh\"}";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let resolver = OfficialAuthResolver::new().unwrap();
        let mut current = reqwest::Url::parse(&format!("{base}/unproved/pd/url?id=1")).unwrap();
        let auth = resolver.follow_to_auth(&mut current, "").unwrap();
        assert_eq!(auth, "abcdefgh");
        server.join().unwrap();
    }

    #[test]
    fn a_successful_page_without_auth_is_requested_only_once() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&requests);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_millis(400);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        counter.fetch_add(1, Ordering::AcqRel);
                        let mut buffer = [0u8; 4096];
                        let _ = stream.read(&mut buffer);
                        let body = "{\"code\":200,\"msg\":\"ok\"}";
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .unwrap();
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        let resolver = OfficialAuthResolver::new().unwrap();
        let mut current = reqwest::Url::parse(&format!("{base}/page")).unwrap();
        let error = resolver.follow_to_auth(&mut current, "").unwrap_err();
        assert_eq!(error.code, "parse_error");
        server.join().unwrap();
        assert_eq!(requests.load(Ordering::Acquire), 1);
    }
}
