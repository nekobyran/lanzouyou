use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use once_cell::sync::OnceCell;
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT};
use serde_json::{json, Value};

use super::crypto::{encrypt_download_payload, encrypt_web_timestamp};
use super::model::{
    PremiumAccountMap, PremiumApiResponse, PremiumLoginResponse, PremiumRawListItem,
    PremiumUserInfoMap,
};
use crate::error::{CoreError, CoreResult};
use crate::model::CloudItem;

pub const API_ORIGIN: &str = "https://apis.ilanzou.com";
pub const WEB_ORIGIN: &str = "https://www.ilanzou.com";
pub const DESKTOP_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

/// iLanzou's API requires literal colons inside appToken; every other query
/// delimiter remains escaped, including percent signs supplied by the server.
pub(crate) fn append_app_token(url: &mut reqwest::Url, token: &str) {
    url.query_pairs_mut().append_pair("appToken", token);
    let query = url
        .query()
        .unwrap()
        .split('&')
        .map(|pair| {
            if pair.starts_with("appToken=") {
                pair.replace("%3A", ":")
            } else {
                pair.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    url.set_query(Some(&query));
}

pub struct PremiumHttpClient {
    pub(super) client: Client,
    cookies: Arc<reqwest::cookie::Jar>,
    uuid: OnceCell<String>,
    pub(super) api_origin: String,
}

impl PremiumHttpClient {
    pub fn new() -> CoreResult<Self> {
        Self::new_session_at(API_ORIGIN.to_owned(), OnceCell::new())
    }

    fn new_session_at(api_origin: String, uuid: OnceCell<String>) -> CoreResult<Self> {
        let mut default_headers = HeaderMap::new();
        default_headers.insert(USER_AGENT, HeaderValue::from_static(DESKTOP_USER_AGENT));
        default_headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        default_headers.insert(ORIGIN, HeaderValue::from_static(WEB_ORIGIN));
        default_headers.insert(
            REFERER,
            HeaderValue::from_static("https://www.ilanzou.com/"),
        );

        let cookies = Arc::new(reqwest::cookie::Jar::default());
        let builder = Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(15))
            .default_headers(default_headers)
            .cookie_provider(cookies.clone());
        #[cfg(test)]
        let builder = builder.no_proxy();
        let client = builder.build().map_err(CoreError::from_reqwest)?;

        Ok(Self {
            client,
            cookies,
            uuid,
            api_origin,
        })
    }

    #[cfg(test)]
    pub(super) fn for_test(api_origin: String) -> Self {
        Self::new_session_at(
            api_origin,
            OnceCell::with_value("synthetic-device".to_owned()),
        )
        .unwrap()
    }

    pub fn cached_uuid(&self) -> Option<&str> {
        self.uuid.get().map(String::as_str)
    }

    pub(super) fn new_session(&self) -> CoreResult<Self> {
        Self::new_session_at(self.api_origin.clone(), self.uuid.clone())
    }

    pub fn with_device_uuid(&self, uuid: &str) -> CoreResult<Self> {
        if uuid.trim().is_empty() || uuid.len() > 256 || uuid.chars().any(char::is_control) {
            return Err(CoreError::invalid("优享设备标识无效"));
        }
        Self::new_session_at(
            self.api_origin.clone(),
            OnceCell::with_value(uuid.to_owned()),
        )
    }

    fn init_uuid(&self) -> CoreResult<String> {
        let raw = self.raw_request("GET", "/unproved/getUuid", None, "")?;
        let response: Value = serde_json::from_str(&raw)
            .map_err(|_| CoreError::parse("优享设备标识响应不是 JSON"))?;
        if response["code"].as_i64() != Some(200) {
            return Err(CoreError::remote("无法从官方服务初始化设备标识", true));
        }
        let uuid = response
            .get("uuid")
            .or_else(|| response.get("data").and_then(|data| data.get("uuid")))
            .or_else(|| response.get("map").and_then(|map| map.get("uuid")))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| CoreError::parse("官方服务未返回设备标识"))?;
        Ok(uuid.to_owned())
    }

    pub fn device_uuid(&self) -> CoreResult<&str> {
        self.uuid
            .get_or_try_init(|| self.init_uuid())
            .map(String::as_str)
    }

    fn now_millis() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn build_url(&self, path: &str, token: &str) -> CoreResult<String> {
        self.build_url_at(path, token, Self::now_millis())
    }

    fn build_url_at(&self, path: &str, token: &str, ts: i64) -> CoreResult<String> {
        let enc_ts = encrypt_web_timestamp(ts);
        let path_clean = path.trim_start_matches('/');

        let uuid = if path.split('?').next() == Some("/unproved/getUuid") {
            ""
        } else {
            self.device_uuid()?
        };
        let mut url = reqwest::Url::parse(&format!("{}/{path_clean}", self.api_origin))
            .map_err(|_| CoreError::invalid("优享接口路径无效"))?;
        for (name, value) in [
            ("uuid", uuid),
            ("devType", "6"),
            ("devCode", uuid),
            ("devModel", "Windows"),
            ("devVersion", "125"),
            ("appVersion", ""),
            ("timestamp", enc_ts.as_str()),
            ("extra", "2"),
        ] {
            if !url.query_pairs().any(|(key, _)| key == name) {
                url.query_pairs_mut().append_pair(name, value);
            }
        }
        if !url.query_pairs().any(|(key, _)| key == "appToken") {
            append_app_token(&mut url, token);
        }
        Ok(url.to_string())
    }

    pub fn raw_request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        token: &str,
    ) -> CoreResult<String> {
        let url = self.build_url(path, token)?;
        let mut req = match method {
            "POST" => self.client.post(&url),
            "GET" => self.client.get(&url),
            _ => {
                return Err(CoreError::invalid(format!(
                    "不支持的 HTTP 请求方法: {method}"
                )))
            }
        };

        if let Some(json_body) = body {
            req = req
                .header(CONTENT_TYPE, "application/json;charset=UTF-8")
                .json(json_body);
        }

        let (status, _, _, text) = send_with_challenge_retry(req, method == "GET")?;

        if !status.is_success() {
            if status.as_u16() == 401 && !token.is_empty() {
                return Err(CoreError::new("session_expired", "优享会话已过期", false));
            }
            return Err(CoreError::remote(
                format!("优享服务返回 HTTP {}", status.as_u16()),
                status.is_server_error(),
            ));
        }
        Ok(text)
    }

    pub fn login(&self, login_name: &str, login_pwd: &str) -> CoreResult<String> {
        let body = json!({
            "loginName": login_name,
            "loginPwd": login_pwd
        });
        let raw = self.raw_request("POST", "/unproved/login", Some(&body), "")?;
        let parsed: PremiumLoginResponse = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("登录响应格式错误: {e}")))?;

        if parsed.code != 200 {
            let msg = if parsed.msg.is_empty() {
                "优享账号或密码错误"
            } else {
                &parsed.msg
            };
            return Err(CoreError::remote(msg, false));
        }

        let token = parsed
            .data
            .and_then(|d| d.app_token)
            .or(parsed.root_app_token)
            .unwrap_or_default();

        if token.trim().is_empty() {
            return Err(CoreError::remote("登录成功但响应缺少会话 Token", false));
        }
        Ok(token)
    }

    pub fn get_user_info(&self, token: &str) -> CoreResult<PremiumUserInfoMap> {
        let raw = self.raw_request("GET", "/proved/user/info/map", None, token)?;
        let resp: PremiumApiResponse<PremiumUserInfoMap> = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("获取用户信息失败: {e}")))?;

        if resp.code == -2 {
            return Err(CoreError::new("session_expired", "优享登录已过期", false));
        }
        if resp.code != 200 {
            let msg = resp
                .msg
                .or(resp.message)
                .unwrap_or_else(|| "查询用户信息失败".to_owned());
            return Err(CoreError::remote(msg, false));
        }

        resp.map
            .or(resp.data)
            .ok_or_else(|| CoreError::parse("优享用户信息响应缺少数据"))
    }

    pub fn get_account_map(&self, token: &str) -> CoreResult<PremiumAccountMap> {
        let raw = self.raw_request("GET", "/proved/user/account/map", None, token)?;
        let resp: PremiumApiResponse<PremiumAccountMap> = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("获取账号容量失败: {e}")))?;

        if resp.code == -2 {
            return Err(CoreError::new("session_expired", "优享登录已过期", false));
        }
        if resp.code != 200 {
            let msg = resp
                .msg
                .or(resp.message)
                .unwrap_or_else(|| "查询账号容量失败".to_owned());
            return Err(CoreError::remote(msg, false));
        }

        resp.map
            .or(resp.data)
            .ok_or_else(|| CoreError::parse("优享容量响应缺少数据"))
    }

    pub fn list_files(
        &self,
        token: &str,
        folder_id: &str,
        offset: u32,
        limit: u32,
    ) -> CoreResult<(Vec<CloudItem>, u32, bool)> {
        let path = format!(
            "/proved/record/file/list?offset={offset}&limit={limit}&folderId={folder_id}&type=0"
        );
        let raw = self.raw_request("GET", &path, None, token)?;
        parse_list_response(&raw, offset)
    }

    pub fn json_request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        token: &str,
    ) -> CoreResult<Value> {
        parse_api_response(&self.raw_request(method, path, body, token)?)
    }

    pub fn recycle_list(
        &self,
        token: &str,
        page: u32,
        limit: u32,
    ) -> CoreResult<(Vec<CloudItem>, u32, bool)> {
        if page == 0 || !(1..=200).contains(&limit) {
            return Err(CoreError::invalid("回收站页码或数量无效"));
        }
        let path = format!("/proved/record/recycle/list?offset={page}&limit={limit}");
        parse_list_response(&self.raw_request("GET", &path, None, token)?, page)
    }

    pub fn recycle_restore(&self, token: &str, id: &str, is_folder: bool) -> CoreResult<Value> {
        self.json_request(
            "POST",
            "/proved/file/resume",
            Some(&item_ids(id, is_folder)),
            token,
        )
    }

    pub fn recycle_purge(&self, token: &str, id: &str, is_folder: bool) -> CoreResult<Value> {
        let mut body = item_ids(id, is_folder);
        body["status"] = json!(-1);
        self.json_request("POST", "/proved/file/delete", Some(&body), token)
    }

    pub fn recycle_empty(&self, token: &str) -> CoreResult<Value> {
        self.json_request(
            "POST",
            "/proved/file/delete",
            Some(&json!({"fileIds":-1,"folderIds":"","status":-1})),
            token,
        )
    }

    pub fn share_with_previous(
        &self,
        token: &str,
        id: &str,
        is_folder: bool,
        code: Option<&str>,
        previous: Option<&Value>,
    ) -> CoreResult<Value> {
        let code = code.unwrap_or_else(|| {
            previous
                .and_then(|value| value["code"].as_str())
                .unwrap_or("")
        });
        if !code.is_empty()
            && (code.len() != 4 || !code.bytes().all(|value| value.is_ascii_alphanumeric()))
        {
            return Err(CoreError::invalid("优享分享提取码必须为4位字母或数字"));
        }
        let mut body = item_ids(id, is_folder);
        for (key, value) in [
            ("shareId", json!("")),
            ("code", json!(code)),
            ("amt", json!("")),
            ("term", json!("")),
            ("showRecommend", json!(0)),
            ("showUpTime", json!(0)),
            ("showDownloads", json!(0)),
            ("showComments", json!(0)),
            ("showStars", json!(0)),
            ("showLikes", json!(0)),
        ] {
            body[key] = previous
                .and_then(|previous| previous.get(key))
                .cloned()
                .unwrap_or(value);
        }
        for key in ["fileIds", "folderIds"] {
            if let Some(value) = previous.and_then(|previous| previous.get(key)) {
                body[key] = value.clone();
            }
        }
        body["code"] = json!(code);
        let root = self.json_request("POST", "/proved/share/url", Some(&body), token)?;
        let url = root["shareUrl"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CoreError::parse("优享分享响应缺少真实分享地址"))?;
        let parsed = reqwest::Url::parse(url).map_err(|_| CoreError::parse("优享分享地址无效"))?;
        if parsed.scheme() != "https"
            || !matches!(parsed.host_str(), Some("www.ilanzou.com" | "ilanzou.com"))
            || !parsed.path().starts_with("/s/")
        {
            return Err(CoreError::parse("优享分享地址不是官方分享"));
        }
        Ok(
            json!({"id":id,"isFolder":is_folder,"shareUrl":url,"password":code,"shareId":root.get("shareId").or_else(|| previous.and_then(|value|value.get("shareId"))),"settings":body}),
        )
    }

    pub fn existing_share(
        &self,
        token: &str,
        id: &str,
        is_folder: bool,
    ) -> CoreResult<Option<Value>> {
        let mut page = 1;
        loop {
            let response = self.json_request(
                "GET",
                &format!("/proved/record/share/list?offset={page}&limit=60"),
                None,
                token,
            )?;
            let items = response["list"]
                .as_array()
                .ok_or_else(|| CoreError::parse("优享分享记录缺少列表"))?;
            let key = if is_folder { "folderIds" } else { "fileIds" };
            if let Some(share) = items.iter().find(|item| {
                item[key]
                    .as_str()
                    .is_some_and(|ids| ids.split(',').any(|value| value.trim() == id))
            }) {
                return Ok(Some(share.clone()));
            }
            let total_page = response["totalPage"]
                .as_u64()
                .ok_or_else(|| CoreError::parse("优享分享记录缺少总页数"))?;
            if page >= total_page {
                return Ok(None);
            }
            page += 1;
        }
    }

    pub fn mkdir(
        &self,
        token: &str,
        parent_id: &str,
        name: &str,
        description: &str,
    ) -> CoreResult<Value> {
        let body = json!({
            "folderDesc": description,
            "folderId": parent_id,
            "folderName": name
        });
        let raw = self.raw_request("POST", "/proved/file/folder/save", Some(&body), token)?;
        let resp: PremiumApiResponse<Value> = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("创建文件夹响应失败: {e}")))?;
        if resp.code != 200 {
            let msg = resp
                .msg
                .or(resp.message)
                .unwrap_or_else(|| "创建文件夹失败".to_owned());
            return Err(CoreError::remote(msg, false));
        }
        Ok(resp.data.or(resp.map).unwrap_or(
            serde_json::from_str(&raw).map_err(|_| CoreError::parse("创建文件夹响应无效"))?,
        ))
    }

    pub fn rename(
        &self,
        token: &str,
        id: &str,
        is_folder: bool,
        name: &str,
        description: &str,
    ) -> CoreResult<Value> {
        let (path, body) = if is_folder {
            (
                "/proved/file/folder/edit",
                json!({
                    "folderDesc": description,
                    "folderId": id,
                    "folderName": name
                }),
            )
        } else {
            (
                "/proved/file/edit",
                json!({
                    "fileDesc": description,
                    "fileId": id,
                    "fileName": name
                }),
            )
        };
        let raw = self.raw_request("POST", path, Some(&body), token)?;
        let resp: PremiumApiResponse<Value> = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("重命名响应失败: {e}")))?;
        if resp.code != 200 {
            let msg = resp
                .msg
                .or(resp.message)
                .unwrap_or_else(|| "重命名失败".to_owned());
            return Err(CoreError::remote(msg, false));
        }
        Ok(json!({"success": true, "name": name}))
    }

    pub fn move_item(
        &self,
        token: &str,
        id: &str,
        is_folder: bool,
        target_id: &str,
    ) -> CoreResult<Value> {
        let body = if is_folder {
            json!({
                "folderIds": id,
                "fileIds": "",
                "targetId": target_id
            })
        } else {
            json!({
                "folderIds": "",
                "fileIds": id,
                "targetId": target_id
            })
        };
        let raw = self.raw_request("POST", "/proved/file/folder/move", Some(&body), token)?;
        let resp: PremiumApiResponse<Value> = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("移动文件响应失败: {e}")))?;
        if resp.code != 200 {
            let msg = resp
                .msg
                .or(resp.message)
                .unwrap_or_else(|| "移动文件失败".to_owned());
            return Err(CoreError::remote(msg, false));
        }
        Ok(json!({"success": true, "targetId": target_id}))
    }

    pub fn delete_item(&self, token: &str, id: &str, is_folder: bool) -> CoreResult<Value> {
        let body = if is_folder {
            json!({
                "folderIds": id,
                "fileIds": "",
                "status": 0
            })
        } else {
            json!({
                "folderIds": "",
                "fileIds": id,
                "status": 0
            })
        };
        let raw = self.raw_request("POST", "/proved/file/delete", Some(&body), token)?;
        let resp: PremiumApiResponse<Value> = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("删除文件响应失败: {e}")))?;
        if resp.code != 200 {
            let msg = resp
                .msg
                .or(resp.message)
                .unwrap_or_else(|| "删除文件失败".to_owned());
            return Err(CoreError::remote(msg, false));
        }
        Ok(json!({"success": true, "deletedId": id}))
    }

    pub fn transfer(&self, token: &str, auth: &str) -> CoreResult<Value> {
        let body = json!({ "auth": auth });
        let raw = self.raw_request("POST", "/proved/pd/transfer", Some(&body), token)?;
        let resp: PremiumApiResponse<Value> = serde_json::from_str(&raw)
            .map_err(|e| CoreError::parse(format!("转存响应失败: {e}")))?;
        if resp.code != 200 {
            let msg = resp
                .msg
                .or(resp.message)
                .unwrap_or_else(|| "转存失败".to_owned());
            // Carry the official business code (for example 507 for a full
            // account) so callers can act on it without parsing message text.
            return Err(
                CoreError::remote(msg, false).with_details(json!({ "remoteCode": resp.code }))
            );
        }
        Ok(json!({"success": true}))
    }

    pub fn download_redirect(
        &self,
        token: &str,
        user_id: &str,
        file_id: &str,
    ) -> CoreResult<String> {
        let ts = Self::now_millis();
        let download_payload = format!("{file_id}|{user_id}");
        let auth_payload = format!("{file_id}|{ts}");

        let download_id = encrypt_download_payload(&download_payload);
        let auth = encrypt_download_payload(&auth_payload);
        let mut url =
            reqwest::Url::parse(&self.build_url_at("/unproved/file/redirect", token, ts)?)
                .map_err(|_| CoreError::invalid("优享下载接口地址无效"))?;
        url.query_pairs_mut().extend_pairs([
            ("downloadId", download_id.as_str()),
            ("auth", auth.as_str()),
            ("enable", "1"),
        ]);

        let no_redirect_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .cookie_provider(self.cookies.clone())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(CoreError::from_reqwest)?;

        let req = no_redirect_client
            .get(url)
            .header(REFERER, "https://www.ilanzou.com/")
            .header(ORIGIN, "https://www.ilanzou.com")
            .header(USER_AGENT, DESKTOP_USER_AGENT);
        let (status, headers, response_url, body) = send_with_challenge_retry(req, true)?;

        if status != reqwest::StatusCode::OK && !status.is_redirection() {
            return Err(CoreError::remote(
                format!("优享下载服务返回 HTTP {}", status.as_u16()),
                status.is_server_error(),
            ));
        }
        let target = if let Some(location) = headers.get(reqwest::header::LOCATION) {
            location
                .to_str()
                .map_err(|_| CoreError::parse("优享下载重定向地址无效"))?
                .to_owned()
        } else if status == reqwest::StatusCode::OK {
            let json: Value = serde_json::from_str(&body)
                .map_err(|_| CoreError::parse("优享下载响应不是有效 JSON"))?;
            if json
                .get("code")
                .is_some_and(|code| code.as_i64() != Some(200))
            {
                return Err(CoreError::remote("优享下载请求失败", false));
            }
            match json.get("url") {
                Some(Value::String(value)) if !value.is_empty() => Some(value.as_str()),
                None | Some(Value::Null) | Some(Value::String(_)) => json
                    .get("data")
                    .and_then(|data| data.get("url"))
                    .and_then(Value::as_str),
                _ => None,
            }
            .ok_or_else(|| CoreError::parse("优享下载响应缺少地址"))?
            .to_owned()
        } else {
            return Err(CoreError::parse("优享下载响应缺少地址"));
        };
        if target.trim().is_empty() {
            return Err(CoreError::parse("优享下载地址为空"));
        }
        let target = response_url
            .join(&target)
            .map_err(|_| CoreError::parse("优享下载地址无效"))?;
        if !matches!(target.scheme(), "http" | "https")
            || !target.username().is_empty()
            || target.password().is_some()
        {
            return Err(CoreError::parse("优享下载地址无效"));
        }
        Ok(target.to_string())
    }
}

fn send_with_challenge_retry(
    request: reqwest::blocking::RequestBuilder,
    retry_get: bool,
) -> CoreResult<(reqwest::StatusCode, HeaderMap, reqwest::Url, String)> {
    let retry = if retry_get { request.try_clone() } else { None };
    let response = request.send().map_err(CoreError::from_reqwest)?;
    let status = response.status();
    let headers = response.headers().clone();
    let url = response.url().clone();
    let body = response.text().map_err(CoreError::from_reqwest)?;
    let challenge = status == reqwest::StatusCode::CONFLICT
        && headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/html"))
        && body.contains("403");
    if challenge {
        if let Some(retry) = retry {
            let response = retry.send().map_err(CoreError::from_reqwest)?;
            let status = response.status();
            let headers = response.headers().clone();
            let url = response.url().clone();
            let body = response.text().map_err(CoreError::from_reqwest)?;
            return Ok((status, headers, url, body));
        }
    }
    Ok((status, headers, url, body))
}

fn convert_raw_item(raw: PremiumRawListItem) -> CoreResult<CloudItem> {
    let is_folder = raw.file_type == 2;
    let id_str = if is_folder {
        raw.folder_id
            .map(val_to_string)
            .ok_or_else(|| CoreError::parse("优享文件夹缺少标识"))?
    } else {
        raw.file_id
            .map(val_to_string)
            .ok_or_else(|| CoreError::parse("优享文件缺少标识"))?
    };
    let name_str = if is_folder {
        raw.folder_name
            .ok_or_else(|| CoreError::parse("优享文件夹缺少名称"))?
    } else {
        raw.file_name
            .ok_or_else(|| CoreError::parse("优享文件缺少名称"))?
    };

    let mut item = if is_folder {
        CloudItem::folder(id_str, name_str)
    } else {
        CloudItem::file(id_str, name_str)
    };

    item.description = if is_folder {
        raw.folder_desc
    } else {
        raw.file_desc
    };
    item.modified_at = raw.upd_time.or(raw.add_time);
    if let Some(sz) = raw.file_size {
        item.size = Some(val_to_string(sz));
    }
    Ok(item)
}

fn item_ids(id: &str, is_folder: bool) -> Value {
    json!({"fileIds":if is_folder {""} else {id}, "folderIds":if is_folder {id} else {""}})
}

fn parse_api_response(raw: &str) -> CoreResult<Value> {
    let root: Value =
        serde_json::from_str(raw).map_err(|_| CoreError::parse("优享响应不是JSON"))?;
    match root["code"].as_i64() {
        Some(200) => Ok(root),
        Some(-2) => Err(CoreError::session_expired()),
        Some(_) => Err(CoreError::remote(
            root["msg"]
                .as_str()
                .or_else(|| root["message"].as_str())
                .unwrap_or("优享操作失败"),
            false,
        )),
        None => Err(CoreError::parse("优享响应缺少状态")),
    }
}

fn parse_list_response(raw: &str, page: u32) -> CoreResult<(Vec<CloudItem>, u32, bool)> {
    let root = parse_api_response(raw)?;
    let response: PremiumApiResponse<Value> =
        serde_json::from_value(root).map_err(|_| CoreError::parse("优享列表格式无效"))?;
    let list = response
        .list
        .ok_or_else(|| CoreError::parse("优享响应缺少文件列表"))?;
    let total = response.total.unwrap_or(list.len() as u32);
    let has_more = response.total_page.is_some_and(|last| page < last);
    Ok((
        list.into_iter()
            .map(convert_raw_item)
            .collect::<CoreResult<Vec<_>>>()?,
        total,
        has_more,
    ))
}

fn val_to_string(v: serde_json::Value) -> String {
    match v {
        Value::String(s) => s,
        Value::Number(n) => n.to_string(),
        _ => v.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    pub(crate) fn official_api(
        responses: Vec<impl AsRef<str> + Send + 'static>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            responses.into_iter().map(|response| {
            let response = response.as_ref();
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&buffer[..read]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..end]);
                    let length: usize = headers.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().unwrap())
                    }).unwrap_or(0);
                    if bytes.len() >= end + 4 + length { break; }
                }
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
            String::from_utf8(bytes).unwrap()
        }).collect()
        });
        (base, worker)
    }

    fn redirect_fixture(status: &str, location: Option<&str>, body: &str) -> CoreResult<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            location.map(|value| format!("Location: {value}\r\n")).unwrap_or_default(),
            body.len(),
        );
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 2048];
            while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
            }
            stream.write_all(response.as_bytes()).unwrap();
        });
        let result =
            PremiumHttpClient::for_test(base).download_redirect("synthetic-token", "42", "10");
        worker.join().unwrap();
        result
    }

    const DOWNLOAD_TARGET: &str = "https://downloads.example.com/file";

    #[test]
    fn download_redirect_accepts_302_location() {
        assert_eq!(
            redirect_fixture("302 Found", Some(DOWNLOAD_TARGET), "").unwrap(),
            DOWNLOAD_TARGET
        );
    }

    #[test]
    fn download_redirect_accepts_200_location() {
        assert_eq!(
            redirect_fixture("200 OK", Some(DOWNLOAD_TARGET), "").unwrap(),
            DOWNLOAD_TARGET
        );
    }

    #[test]
    fn download_redirect_accepts_200_json_url() {
        assert_eq!(
            redirect_fixture(
                "200 OK",
                None,
                r#"{"url":"https://downloads.example.com/file"}"#
            )
            .unwrap(),
            DOWNLOAD_TARGET
        );
    }

    #[test]
    fn download_redirect_accepts_200_json_data_url() {
        for body in [
            r#"{"code":200,"data":{"url":"https://downloads.example.com/file"}}"#,
            r#"{"code":200,"url":"","data":{"url":"https://downloads.example.com/file"}}"#,
            r#"{"code":200,"url":null,"data":{"url":"https://downloads.example.com/file"}}"#,
        ] {
            assert_eq!(
                redirect_fixture("200 OK", None, body).unwrap(),
                DOWNLOAD_TARGET
            );
        }
    }

    #[test]
    fn download_redirect_rejects_javascript_location() {
        assert!(redirect_fixture("302 Found", Some("javascript:alert(1)"), "").is_err());
    }

    #[test]
    fn download_redirect_rejects_location_userinfo() {
        assert!(redirect_fixture("302 Found", Some("https://user@example.com/file"), "").is_err());
    }

    #[test]
    fn download_redirect_rejects_file_url() {
        assert!(redirect_fixture("200 OK", None, r#"{"url":"file:///tmp/item"}"#).is_err());
    }

    #[test]
    fn download_redirect_rejects_empty_url() {
        assert!(redirect_fixture("200 OK", None, r#"{"url":""}"#).is_err());
    }

    #[test]
    fn download_redirect_rejects_business_failure_with_url() {
        assert!(redirect_fixture(
            "200 OK",
            None,
            r#"{"code":403,"url":"https://downloads.example.com/file"}"#
        )
        .is_err());
    }

    #[test]
    fn download_redirect_rejects_http_failure_with_location() {
        assert!(redirect_fixture("403 Forbidden", Some(DOWNLOAD_TARGET), "").is_err());
    }

    fn download_challenge_fixture(
        redirect: bool,
        method: &str,
        status: &str,
        content_type: &str,
        body: &str,
        recover: bool,
    ) -> (CoreResult<String>, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let first = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nSet-Cookie: challenge=synthetic; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let success = if redirect {
            format!("HTTP/1.1 302 Found\r\nLocation: {DOWNLOAD_TARGET}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        } else {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_owned()
        };
        let worker = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let mut requests = Vec::new();
            while std::time::Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("fixture accept failed: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 2048];
                while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                }
                requests.push(String::from_utf8(bytes).unwrap().to_ascii_lowercase());
                let response = if requests.len() > 1 && recover {
                    &success
                } else {
                    &first
                };
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        let client = PremiumHttpClient::for_test(base);
        let result = if redirect {
            client.download_redirect("synthetic-token", "42", "10")
        } else {
            client.raw_request(method, "/fixture", None, "synthetic-token")
        };
        (result, worker.join().unwrap())
    }

    #[test]
    fn download_challenge_raw_get_retries_with_session_cookie() {
        let (result, requests) =
            download_challenge_fixture(false, "GET", "409 Conflict", "text/html", "403", true);
        assert_eq!(result.unwrap(), "{}");
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("cookie: challenge=synthetic"));
    }

    #[test]
    fn download_challenge_redirect_get_retries_with_session_cookie() {
        let (result, requests) =
            download_challenge_fixture(true, "GET", "409 Conflict", "text/html", "403", true);
        assert_eq!(result.unwrap(), DOWNLOAD_TARGET);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("cookie: challenge=synthetic"));
    }

    #[test]
    fn download_challenge_raw_get_retries_at_most_once() {
        let (result, requests) =
            download_challenge_fixture(false, "GET", "409 Conflict", "text/html", "403", false);
        assert!(result.is_err());
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn download_challenge_redirect_get_retries_at_most_once() {
        let (result, requests) =
            download_challenge_fixture(true, "GET", "409 Conflict", "text/html", "403", false);
        assert!(result.is_err());
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn download_challenge_nonmatching_responses_do_not_retry() {
        for (status, content_type, body) in [
            ("403 Forbidden", "text/html", "403"),
            ("409 Conflict", "application/json", "403"),
            ("409 Conflict", "text/html", "conflict"),
        ] {
            let (result, requests) =
                download_challenge_fixture(false, "GET", status, content_type, body, true);
            assert!(result.is_err());
            assert_eq!(requests.len(), 1);
        }
    }

    #[test]
    fn download_challenge_post_is_not_replayed() {
        let (result, requests) =
            download_challenge_fixture(false, "POST", "409 Conflict", "text/html", "403", true);
        assert!(result.is_err());
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn premium_console_cookie_session_survives_requests_without_crossing_accounts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            (0..4).map(|index| {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 2048];
                while !bytes.windows(4).any(|part|part == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                }
                let cookie = if index == 0 { "Set-Cookie: console_session=synthetic; Path=/\r\n" } else { "" };
                let status = if index == 1 { "302 Found\r\nLocation: /payload" } else { "200 OK" };
                write!(stream,"HTTP/1.1 {status}\r\n{cookie}Content-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
                String::from_utf8(bytes).unwrap().to_ascii_lowercase()
            }).collect::<Vec<_>>()
        });
        let client = PremiumHttpClient::for_test(base.clone());
        client.client.get(&base).send().unwrap();
        assert_eq!(
            client
                .download_redirect("synthetic-token", "42", "10")
                .unwrap(),
            format!("{base}/payload")
        );
        client.client.get(&base).send().unwrap();
        let restored = client.with_device_uuid("other-device").unwrap();
        restored.client.get(&base).send().unwrap();
        let requests = worker.join().unwrap();
        assert!(requests[1].contains("cookie: console_session=synthetic"));
        assert!(requests[2].contains("cookie: console_session=synthetic"));
        assert!(
            !requests[3].contains("cookie:"),
            "another account inherited console cookies"
        );
    }

    #[test]
    fn updating_share_preserves_server_identity_and_expiry() {
        let (base, worker) = official_api(vec![
            r#"{"code":200,"shareUrl":"https://www.ilanzou.com/s/existing"}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let previous = json!({"shareId":23,"fileIds":"10","folderIds":"","term":"2099-01-01 00:00:00","amt":7,"showLikes":1,"code":"old1"});
        let result = client
            .share_with_previous(
                "synthetic-token",
                "10",
                false,
                Some("new2"),
                Some(&previous),
            )
            .unwrap();
        assert_eq!(result["shareId"], 23);
        let requests = worker.join().unwrap();
        let body: Value =
            serde_json::from_str(requests[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["shareId"], 23);
        assert_eq!(body["term"], previous["term"]);
        assert_eq!(body["amt"], 7);
        assert_eq!(body["showLikes"], 1);
        assert_eq!(body["code"], "new2");
    }

    #[test]
    fn recycle_and_share_use_official_requests_and_return_server_identity() {
        let (base, worker) = official_api(vec![
            r#"{"code":200,"list":[{"fileType":1,"fileId":10,"fileName":"removed.txt","fileDesc":"retained"}],"total":1,"totalPage":1}"#,
            r#"{"code":200}"#,
            r#"{"code":200}"#,
            r#"{"code":200}"#,
            r#"{"code":200,"shareUrl":"https://www.ilanzou.com/s/serverGenerated"}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let (items, total, more) = client.recycle_list("synthetic-token", 1, 60).unwrap();
        assert_eq!(items[0].id, "10");
        assert_eq!(items[0].description.as_deref(), Some("retained"));
        assert_eq!(total, 1);
        assert!(!more);
        client
            .recycle_restore("synthetic-token", "10", false)
            .unwrap();
        client
            .recycle_purge("synthetic-token", "10", false)
            .unwrap();
        client.recycle_empty("synthetic-token").unwrap();
        let share = client
            .share_with_previous("synthetic-token", "10", false, Some("a1B2"), None)
            .unwrap();
        assert_eq!(
            share["shareUrl"],
            "https://www.ilanzou.com/s/serverGenerated"
        );
        let requests = worker.join().unwrap();
        assert!(requests[0].starts_with("GET /proved/record/recycle/list?"));
        assert!(requests[1].starts_with("POST /proved/file/resume?"));
        assert!(requests[2].starts_with("POST /proved/file/delete?"));
        let body = |index: usize| {
            serde_json::from_str::<Value>(requests[index].split("\r\n\r\n").nth(1).unwrap())
                .unwrap()
        };
        assert_eq!(body(1), json!({"fileIds":"10","folderIds":""}));
        assert_eq!(body(2)["status"], -1);
        assert_eq!(body(3)["fileIds"], -1);
        assert_eq!(body(4)["code"], "a1B2");
        assert_eq!(body(4)["shareId"], "");
    }

    #[test]
    fn server_errors_and_incomplete_success_do_not_become_fake_results() {
        let (base, worker) =
            official_api(vec![r#"{"code":-2,"msg":"expired"}"#, r#"{"code":200}"#]);
        let client = PremiumHttpClient::for_test(base);
        assert_eq!(
            client
                .recycle_list("synthetic-token", 1, 60)
                .unwrap_err()
                .code,
            "session_expired"
        );
        assert_eq!(
            client
                .share_with_previous("synthetic-token", "10", false, Some(""), None)
                .unwrap_err()
                .code,
            "parse_error"
        );
        worker.join().unwrap();
        assert!(parse_list_response(r#"{"code":200}"#, 1).is_err());
    }

    #[test]
    fn test_api_app_token_protocol_encoding() {
        let client = PremiumHttpClient::for_test("http://127.0.0.1:1".into());
        let token = "synthetic:opaque&extra=9+/%3A?#";
        let raw = client.build_url("/proved/user/account/map", token).unwrap();
        assert!(raw.contains("appToken=synthetic:opaque%26extra%3D9%2B%2F%253A%3F%23"));
        let url = reqwest::Url::parse(&raw).unwrap();
        assert_eq!(
            url.query_pairs().filter(|(key, _)| key == "extra").count(),
            1
        );
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "appToken")
                .unwrap()
                .1,
            token
        );
    }

    #[test]
    fn test_download_app_token_protocol_encoding() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let location = format!("{base}/download.zip");
        let response_location = "/download.zip";
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: {response_location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            String::from_utf8(request).unwrap()
        });
        let client = PremiumHttpClient::for_test(base.clone());
        let token = "synthetic:opaque&extra=9+/%3A?#";
        assert_eq!(
            client
                .download_redirect(token, "test-user", "test-file")
                .unwrap(),
            location
        );
        let request = worker.join().unwrap();
        let path = request
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        assert!(path.contains("appToken=synthetic:opaque%26extra%3D9%2B%2F%253A%3F%23"));
        let url = reqwest::Url::parse(&format!("{base}{path}")).unwrap();
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "appToken")
                .unwrap()
                .1,
            token
        );
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "enable")
                .unwrap()
                .1,
            "1"
        );
        assert_eq!(
            url.query_pairs().filter(|(key, _)| key == "extra").count(),
            1
        );
    }

    #[test]
    fn test_query_parameters_and_device_fields_are_one_query() {
        let client = PremiumHttpClient::for_test(API_ORIGIN.to_owned());
        let raw = client
            .build_url(
                "/proved/record/file/list?offset=1&limit=60&folderId=0&extra=1",
                "synthetic-token",
            )
            .unwrap();
        let url = reqwest::Url::parse(&raw).unwrap();
        let pairs: Vec<_> = url.query_pairs().collect();
        assert_eq!(
            pairs
                .iter()
                .find(|(key, _)| key == "folderId")
                .map(|(_, value)| value.as_ref()),
            Some("0")
        );
        assert_eq!(pairs.iter().filter(|(key, _)| key == "extra").count(), 1);
        assert_eq!(
            pairs
                .iter()
                .find(|(key, _)| key == "extra")
                .map(|(_, value)| value.as_ref()),
            Some("1")
        );
        assert_eq!(
            pairs
                .iter()
                .find(|(key, _)| key == "appToken")
                .map(|(_, value)| value.as_ref()),
            Some("synthetic-token")
        );
    }
}
