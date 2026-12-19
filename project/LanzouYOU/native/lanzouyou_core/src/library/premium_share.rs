use once_cell::sync::Lazy;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use reqwest::{Method, Url};
use serde_json::Value;

use super::{
    model::{LibraryFolder, LibraryItem, LibraryResolved, LibrarySource, LibrarySourceKind},
    session::{LibraryTransport, OfficialResponse},
    url::SecurityPolicy,
};
use crate::{
    error::{CoreError, CoreResult},
    operation::OperationHandle,
    premium::crypto::{encrypt_download_payload, encrypt_web_timestamp},
};

const PUBLIC_API: &str = "https://apis.ilanzou.com";
const WEB_ORIGIN: &str = "https://www.ilanzou.com/";
const PAGE_SIZE: u32 = 60;

#[derive(Clone, Default)]
pub(crate) struct PremiumAuthorization {
    pub token: String,
    pub user_id: String,
    pub uuid: String,
}

static AUTHORIZATION: Lazy<Mutex<PremiumAuthorization>> =
    Lazy::new(|| Mutex::new(PremiumAuthorization::default()));

pub(crate) fn set_authorization(authorization: PremiumAuthorization) {
    *AUTHORIZATION.lock().unwrap() = authorization;
}

pub(crate) fn is_premium_share(value: &str) -> bool {
    Url::parse(value).ok().is_some_and(|url| {
        matches!(url.host_str(), Some("www.ilanzou.com" | "ilanzou.com"))
            && url.path().starts_with("/s/")
    })
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

struct PremiumShare {
    source: LibrarySource,
    folder: LibraryFolder,
}

pub(crate) struct PremiumBrowser {
    share: PremiumShare,
    transport: LibraryTransport,
    uuid: String,
    authorization: PremiumAuthorization,
    code: String,
}

impl PremiumShare {
    fn from_response(source: LibrarySource, response: &Value) -> CoreResult<Self> {
        require_success(response, !source.password.is_empty())?;
        let groups = response["list"]
            .as_array()
            .ok_or_else(|| CoreError::parse("优享分享响应缺少列表"))?;
        let group = groups
            .first()
            .ok_or_else(|| CoreError::new("share_cancelled", "优享分享已取消或不存在", false))?;
        value_id(&group["userId"])?;
        let files = group["fileList"]
            .as_array()
            .ok_or_else(|| CoreError::parse("优享分享响应缺少文件列表"))?;
        let root_folder = files.len() == 1 && files[0]["fileType"].as_i64() == Some(2);
        let folder_id = selection(&source.share_url, "lanzou-folder")
            .or_else(|| {
                root_folder
                    .then(|| value_id(&files[0]["folderId"]).ok())
                    .flatten()
            })
            .unwrap_or_default();
        let root_title = if files.len() == 1 {
            item_name(&files[0])?
        } else {
            source.title.clone()
        };
        let title = if root_title.is_empty() {
            "优享分享".to_owned()
        } else {
            root_title
        };
        let items = files
            .iter()
            .map(|raw| map_item(raw, &source, &title, ""))
            .collect::<CoreResult<Vec<_>>>()?;
        let folder = LibraryFolder {
            source_id: source.source_id.clone(),
            kind: if files.len() == 1 && !root_folder {
                LibrarySourceKind::SingleSoftware
            } else {
                LibrarySourceKind::Directory
            },
            title,
            publisher: group["map"]["userName"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            avatar_url: group["map"]["avatar"]
                .as_str()
                .filter(|url| url.starts_with("https://"))
                .unwrap_or_default()
                .to_owned(),
            description: group["shareDesc"].as_str().unwrap_or_default().to_owned(),
            save_url: source.share_url.clone(),
            url: source.share_url.clone(),
            folder_id,
            page: 1,
            items,
            ..LibraryFolder::default()
        };
        Ok(Self { source, folder })
    }
}

impl PremiumBrowser {
    pub(crate) fn open(
        source: LibrarySource,
        transport: LibraryTransport,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<Self> {
        let origin = api_origin(&transport.policy);
        let authorization = AUTHORIZATION.lock().unwrap().clone();
        let uuid = if !authorization.uuid.is_empty() {
            authorization.uuid.clone()
        } else {
            let uuid_url = api_url(&origin, "/unproved/getUuid", "", &[])?;
            let response = request_json(
                &transport,
                Method::GET,
                &uuid_url,
                operation,
                deadline,
                false,
            )?;
            response["uuid"]
                .as_str()
                .filter(|uuid| !uuid.is_empty())
                .ok_or_else(|| CoreError::parse("优享服务未返回设备标识"))?
                .to_owned()
        };
        let preflight = api_url(&origin, "/unproved/buy/vip/list", &uuid, &[])?;
        request_json(
            &transport,
            Method::POST,
            &preflight,
            operation,
            deadline,
            false,
        )?;
        let token = share_token(&source.share_url)?;
        let code = if source.password.is_empty() {
            let share = Url::parse(&source.share_url).unwrap();
            share
                .query_pairs()
                .find(|(key, _)| key == "code")
                .map(|(_, value)| value.into_owned())
                .or_else(|| {
                    share
                        .query_pairs()
                        .find(|(key, _)| key == "pwd")
                        .map(|(_, value)| value.into_owned())
                })
                .unwrap_or_default()
        } else {
            source.password.clone()
        };
        let url = api_url(
            &origin,
            "/unproved/recommend/list",
            &uuid,
            &[
                ("shareId", &token),
                ("type", "0"),
                ("offset", "1"),
                ("limit", "60"),
                ("code", &code),
            ],
        )?;
        let response = request_json(
            &transport,
            Method::POST,
            &url,
            operation,
            deadline,
            !code.is_empty(),
        )?;
        Ok(Self {
            share: PremiumShare::from_response(source, &response)?,
            transport,
            uuid,
            authorization,
            code,
        })
    }

    pub(crate) fn metadata(&self) -> LibraryFolder {
        let mut folder = self.share.folder.clone();
        folder.items.clear();
        folder
    }

    pub(crate) fn browse(
        &self,
        page: u32,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<LibraryFolder> {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let mut folder = self.share.folder.clone();
        folder.page = page.max(1);
        if folder.folder_id.is_empty() {
            if page > 1 {
                folder.items.clear();
            }
            return Ok(folder);
        }
        let origin = api_origin(&self.transport.policy);
        let token = share_token(&self.share.source.share_url)?;
        let page = page.max(1).to_string();
        let url = api_url(
            &origin,
            "/unproved/share/list",
            &self.uuid,
            &[
                ("shareId", &token),
                ("folderId", &folder.folder_id),
                ("offset", &page),
                ("limit", "60"),
                ("code", &self.code),
            ],
        )?;
        let response = request_json(
            &self.transport,
            Method::POST,
            &url,
            operation,
            deadline,
            !self.code.is_empty(),
        )?;
        let files = response["list"]
            .as_array()
            .ok_or_else(|| CoreError::parse("优享目录响应缺少列表"))?;
        folder.items = files
            .iter()
            .map(|raw| map_item(raw, &self.share.source, &folder.title, &folder.folder_id))
            .collect::<CoreResult<Vec<_>>>()?;
        folder.has_more = match response["totalPage"].as_u64() {
            Some(total) => (folder.page as u64) < total,
            None => files.len() == PAGE_SIZE as usize,
        };
        if let Some(title) = response["map"]["folderName"]
            .as_str()
            .filter(|title| !title.is_empty())
        {
            folder.title = title.to_owned();
        }
        Ok(folder)
    }

    pub(crate) fn resolve(
        &self,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<LibraryResolved> {
        let folder = self.browse(1, operation, None)?;
        let selected = selection(&self.share.source.share_url, "lanzou-file");
        let item = if let Some(id) = selected.as_deref() {
            let mut page = folder;
            loop {
                if let Some(item) = page
                    .items
                    .iter()
                    .find(|item| selection(&item.url, "lanzou-file").as_deref() == Some(id))
                {
                    break item.clone();
                }
                if !page.has_more {
                    return Err(CoreError::parse("优享目录中未找到选择的文件"));
                }
                page = self.browse(page.page + 1, operation, None)?;
            }
        } else {
            if folder.items.len() != 1 || folder.items[0].is_folder {
                return Err(CoreError::invalid("请先选择优享分享中的具体文件"));
            }
            folder.items[0].clone()
        };
        if item.is_folder {
            return Err(CoreError::invalid("请选择具体文件下载"));
        }
        let file_id = selection(&item.url, "lanzou-file")
            .ok_or_else(|| CoreError::parse("优享文件缺少标识"))?;
        let timestamp = now_millis();
        let download_id =
            encrypt_download_payload(&format!("{file_id}|{}", self.authorization.user_id));
        let auth = encrypt_download_payload(&format!("{file_id}|{timestamp}"));
        let share_id = share_token(&self.share.source.share_url)?;
        let mut fields = vec![
            ("downloadId", download_id.as_str()),
            ("auth", auth.as_str()),
            ("shareId", share_id.as_str()),
            ("enable", "1"),
        ];
        if !self.authorization.token.is_empty() {
            fields.push(("appToken", self.authorization.token.as_str()));
        }
        let url = if self.authorization.token.is_empty() {
            let mut url = Url::parse(&format!(
                "{}/unproved/file/redirect",
                anonymous_download_origin(&self.transport.policy)
            ))
            .map_err(|_| CoreError::parse("优享接口地址无效"))?;
            let timestamp = encrypt_web_timestamp(timestamp);
            // Anonymous downloads use the public site's ordered query contract.
            url.query_pairs_mut().extend_pairs([
                ("downloadId", download_id.as_str()),
                ("enable", "0"),
                ("devType", "6"),
                ("uuid", self.uuid.as_str()),
                ("timestamp", timestamp.as_str()),
                ("auth", auth.as_str()),
                ("shareId", share_id.as_str()),
            ]);
            url.to_string()
        } else {
            api_url_at(
                &api_origin(&self.transport.policy),
                "/unproved/file/redirect",
                &self.uuid,
                &fields,
                timestamp,
            )?
        };
        match self.transport.public_api_request(
            Method::GET,
            &url,
            &referer(&self.transport.policy),
            operation,
            None,
        )? {
            OfficialResponse::Redirect(url) => Ok(LibraryResolved {
                url,
                file_name: item.title,
            }),
            OfficialResponse::Body(body) => {
                let response: Value = serde_json::from_str(&body)
                    .map_err(|_| CoreError::parse("优享下载未返回直链"))?;
                require_success(&response, !self.code.is_empty())?;
                Err(CoreError::parse("优享下载未返回真实重定向"))
            }
        }
    }
}

fn share_token(value: &str) -> CoreResult<String> {
    let url = Url::parse(value).map_err(|_| CoreError::invalid("优享分享地址无效"))?;
    url.path()
        .strip_prefix("/s/")
        .filter(|token| !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .map(str::to_owned)
        .ok_or_else(|| CoreError::invalid("优享分享标识无效"))
}

fn selection(value: &str, key: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    reqwest::Url::parse(&format!("https://selector.test/?{}", url.fragment()?))
        .ok()?
        .query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn map_item(
    raw: &Value,
    source: &LibrarySource,
    title: &str,
    parent: &str,
) -> CoreResult<LibraryItem> {
    let is_folder = raw["fileType"].as_i64() == Some(2);
    let id = value_id(&raw[if is_folder { "folderId" } else { "fileId" }])?;
    let mut url =
        Url::parse(&source.share_url).map_err(|_| CoreError::parse("优享分享地址无效"))?;
    let selector = if is_folder {
        format!("lanzou-folder={id}")
    } else if parent.is_empty() {
        format!("lanzou-file={id}")
    } else {
        format!("lanzou-folder={parent}&lanzou-file={id}")
    };
    url.set_fragment(Some(&selector));
    Ok(LibraryItem {
        source_id: source.source_id.clone(),
        title: item_name(raw)?,
        url: url.to_string(),
        share_url: url.to_string(),
        size: raw["fileSize"]
            .as_u64()
            .map(|kb| format!("{kb} KiB"))
            .unwrap_or_default(),
        time: raw["updTime"].as_str().unwrap_or_default().to_owned(),
        description: raw[if is_folder { "folderDesc" } else { "fileDesc" }]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        source: title.to_owned(),
        folder_id: if is_folder { id } else { String::new() },
        is_folder,
        ..LibraryItem::default()
    })
}

fn item_name(raw: &Value) -> CoreResult<String> {
    raw[if raw["fileType"].as_i64() == Some(2) {
        "folderName"
    } else {
        "fileName"
    }]
    .as_str()
    .filter(|name| !name.is_empty())
    .map(str::to_owned)
    .ok_or_else(|| CoreError::parse("优享文件缺少名称"))
}

fn value_id(value: &Value) -> CoreResult<String> {
    match value {
        Value::String(value) if !value.is_empty() => Ok(value.clone()),
        Value::Number(value) => Ok(value.to_string()),
        _ => Err(CoreError::parse("优享响应缺少真实标识")),
    }
}

fn require_success(value: &Value, has_code: bool) -> CoreResult<()> {
    if value["code"].as_i64() == Some(200) {
        return Ok(());
    }
    let message = value["msg"].as_str().unwrap_or("优享接口未返回有效结果");
    if message.contains("密码") || message.contains("提取码") {
        return Err(CoreError::new(
            if has_code {
                "access_code_invalid"
            } else {
                "access_code_required"
            },
            if has_code {
                "优享提取码不正确"
            } else {
                "此优享分享需要提取码"
            },
            false,
        ));
    }
    Err(CoreError::remote(message, false))
}

fn api_origin(policy: &SecurityPolicy) -> String {
    #[cfg(test)]
    if let SecurityPolicy::Test { origin } = policy {
        return origin.clone();
    }
    let _ = policy;
    PUBLIC_API.to_owned()
}

fn anonymous_download_origin(policy: &SecurityPolicy) -> String {
    #[cfg(test)]
    if let SecurityPolicy::Test { origin } = policy {
        return origin.clone();
    }
    let _ = policy;
    "https://apix.ilanzou.com".to_owned()
}

fn referer(policy: &SecurityPolicy) -> String {
    #[cfg(test)]
    if let SecurityPolicy::Test { origin } = policy {
        return format!("{origin}/");
    }
    let _ = policy;
    WEB_ORIGIN.to_owned()
}

fn api_url(origin: &str, path: &str, uuid: &str, fields: &[(&str, &str)]) -> CoreResult<String> {
    api_url_at(origin, path, uuid, fields, now_millis())
}

fn api_url_at(
    origin: &str,
    path: &str,
    uuid: &str,
    fields: &[(&str, &str)],
    timestamp_ms: i64,
) -> CoreResult<String> {
    let mut url =
        Url::parse(&format!("{origin}{path}")).map_err(|_| CoreError::parse("优享接口地址无效"))?;
    let timestamp = encrypt_web_timestamp(timestamp_ms);
    url.query_pairs_mut().extend_pairs([
        ("uuid", uuid),
        ("devCode", uuid),
        ("devType", "6"),
        ("devModel", "Chrome"),
        ("devVersion", "125"),
        ("appVersion", ""),
        ("extra", "2"),
        ("timestamp", &timestamp),
    ]);
    for (name, value) in fields {
        if *name == "appToken" {
            crate::premium::client::append_app_token(&mut url, value);
        } else {
            url.query_pairs_mut().append_pair(name, value);
        }
    }
    Ok(url.to_string())
}

fn request_json(
    transport: &LibraryTransport,
    method: Method,
    url: &str,
    operation: Option<&OperationHandle>,
    deadline: Option<Instant>,
    has_code: bool,
) -> CoreResult<Value> {
    match transport.public_api_request(
        method,
        url,
        &referer(&transport.policy),
        operation,
        deadline,
    )? {
        OfficialResponse::Body(body) => {
            let value: Value = serde_json::from_str(&body)
                .map_err(|_| CoreError::parse("优享公共接口返回格式无效"))?;
            require_success(&value, has_code)?;
            Ok(value)
        }
        OfficialResponse::Redirect(_) => Err(CoreError::parse("优享列表接口返回了非预期跳转")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        model::LibrarySource,
        url::{normalize_public_share_url, SecurityPolicy},
    };
    use super::*;
    use serde_json::json;

    /// The crate keeps one process-wide premium authorization. Tests that
    /// replace it must not overlap, otherwise a concurrently restored ordinary
    /// session clears another test's synthetic premium authorization.
    static AUTHORIZATION_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_authorization() -> std::sync::MutexGuard<'static, ()> {
        AUTHORIZATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check_protected_share_code(query: &str, explicit_password: &str, expected_code: &str) {
        let _guard = lock_authorization();
        let previous = AUTHORIZATION.lock().unwrap().clone();
        set_authorization(PremiumAuthorization::default());
        let (origin, worker) = crate::premium::client::tests::official_api(vec![
            r#"{"code":200,"uuid":"fixture-device"}"#,
            r#"{"code":200}"#,
            r#"{"code":200,"list":[{"userId":456,"fileList":[{"fileType":2,"folderId":42,"folderName":"Folder"}]}]}"#,
            r#"{"code":200,"totalPage":1,"list":[{"fileType":1,"fileId":789,"fileName":"file.zip"}]}"#,
            r#"{"code":200,"totalPage":1,"list":[{"fileType":1,"fileId":789,"fileName":"file.zip"}]}"#,
            r#"{"code":200}"#,
        ]);
        let source = LibrarySource {
            source_id: "protected-fixture".into(),
            title: String::new(),
            share_url: normalize_public_share_url(
                &format!("https://www.ilanzou.com/s/fixtureShare?{query}#lanzou-folder=42&lanzou-file=789"),
                &SecurityPolicy::Production,
            ).unwrap(),
            password: explicit_password.into(),
        };
        let browser = PremiumBrowser::open(
            source,
            LibraryTransport::for_test(origin.clone()).unwrap(),
            None,
            None,
        )
        .unwrap();
        let listing = browser.browse(1, None, None).unwrap();
        assert_eq!(listing.items.len(), 1);
        // The fixture intentionally returns JSON instead of a redirect, after
        // file resolution has performed its second protected listing request.
        assert!(browser.resolve(None).is_err());
        let requests = worker.join().unwrap();
        set_authorization(previous);
        let urls: Vec<_> = requests
            .iter()
            .map(|request| {
                let target = request
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap();
                Url::parse(&format!("{origin}{target}")).unwrap()
            })
            .collect();
        assert_eq!(urls[2].path(), "/unproved/recommend/list");
        assert_eq!(urls[3].path(), "/unproved/share/list");
        assert_eq!(urls[4].path(), "/unproved/share/list");
        assert_eq!(urls[5].path(), "/unproved/file/redirect");
        for url in &urls[2..5] {
            assert_eq!(
                url.query_pairs()
                    .find(|(name, _)| name == "code")
                    .map(|(_, value)| value.into_owned())
                    .as_deref(),
                Some(expected_code),
            );
        }
    }

    #[test]
    fn test_premium_url_code_survives_browse_and_file_resolution() {
        check_protected_share_code("code=urlcode", "", "urlcode");
    }

    #[test]
    fn test_premium_explicit_password_wins_over_url_code() {
        check_protected_share_code("code=urlcode", "explicitcode", "explicitcode");
    }

    #[test]
    fn test_premium_resource_pwd_survives_browse_and_file_resolution() {
        check_protected_share_code("pwd=resourcecode", "", "resourcecode");
    }

    #[test]
    fn test_premium_resource_code_precedes_pwd() {
        check_protected_share_code("pwd=resourcecode&code=urlcode", "", "urlcode");
    }

    #[test]
    fn test_premium_resource_explicit_password_precedes_pwd() {
        check_protected_share_code("pwd=resourcecode", "explicitcode", "explicitcode");
    }

    #[test]
    fn ordinary_account_activation_releases_previous_premium_public_authorization() {
        let _guard = lock_authorization();
        let previous = AUTHORIZATION.lock().unwrap().clone();
        set_authorization(PremiumAuthorization {
            token: "synthetic-premium-session".into(),
            user_id: "synthetic-premium-user".into(),
            uuid: "synthetic-premium-device".into(),
        });
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            "<script>var url='?uid=123&x=1'; data:{'vei':'456'}</script>",
        ]);
        let mut ordinary = crate::session::SessionClient::for_test(base).unwrap();
        let failed = crate::dispatch::execute(
            &mut ordinary,
            crate::model::Command::RestoreSession {
                cookie: String::new(),
            },
            None,
        );
        let retained_after_failure = AUTHORIZATION.lock().unwrap().token.clone();
        let logout = crate::dispatch::execute(&mut ordinary, crate::model::Command::Logout, None);
        let retained_after_inactive_logout = AUTHORIZATION.lock().unwrap().token.clone();
        let restored = crate::dispatch::execute(
            &mut ordinary,
            crate::model::Command::RestoreSession {
                cookie: "phpdisk_info=synthetic-ordinary-session".into(),
            },
            None,
        );
        let selected = AUTHORIZATION.lock().unwrap().clone();
        set_authorization(previous);
        worker.join().unwrap();

        assert!(failed.is_err());
        assert!(logout.is_ok());
        assert_eq!(retained_after_failure, "synthetic-premium-session");
        assert_eq!(retained_after_inactive_logout, "synthetic-premium-session");
        assert_eq!(restored.unwrap()["authenticated"], true);
        assert!(
            selected.token.is_empty(),
            "ordinary activation retained a different account's premium authorization"
        );
        assert!(selected.user_id.is_empty());
        assert!(selected.uuid.is_empty());
    }

    #[test]
    fn anonymous_small_share_requests_the_official_download_redirect() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let worker_origin = origin.clone();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|value| value == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: {worker_origin}/public-image.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            String::from_utf8(request).unwrap()
        });
        let source = LibrarySource {
            source_id: "anonymous-image".into(),
            title: String::new(),
            share_url: "https://www.ilanzou.com/s/smallImage".into(),
            password: String::new(),
        };
        let share = PremiumShare::from_response(source, &json!({"code":200,"list":[{
            "userId":456,"fileList":[{"fileType":1,"fileId":789,"fileName":"public-image.png","fileSize":128}]
        }]})).unwrap();
        let browser = PremiumBrowser {
            share,
            transport: LibraryTransport::for_test(origin.clone()).unwrap(),
            uuid: "synthetic-device".into(),
            authorization: PremiumAuthorization::default(),
            code: String::new(),
        };
        let resolved = browser.resolve(None).unwrap();
        assert_eq!(resolved.file_name, "public-image.png");
        assert_eq!(resolved.url, format!("{origin}/public-image.png"));
        let request = worker.join().unwrap();
        let path = request
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        let url = Url::parse(&format!("{origin}{path}")).unwrap();
        let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/unproved/file/redirect");
        assert_eq!(query["downloadId"], encrypt_download_payload("789|"));
        assert_eq!(query["shareId"], "smallImage");
        assert_eq!(query["enable"], "0");
        assert_eq!(query["devType"], "6");
        assert!(!query.contains_key("devCode"));
        assert!(!query.contains_key("extra"));
        assert!(!query.contains_key("appToken"));
        assert_eq!(
            url.query_pairs()
                .map(|(name, _)| name.into_owned())
                .collect::<Vec<_>>(),
            [
                "downloadId",
                "enable",
                "devType",
                "uuid",
                "timestamp",
                "auth",
                "shareId"
            ]
        );
    }

    #[test]
    fn test_public_download_app_token_protocol_encoding() {
        let token = "synthetic:opaque&extra=9+/%3A?#";
        let raw = api_url_at(
            "https://apis.ilanzou.com",
            "/unproved/file/redirect",
            "synthetic-device",
            &[("appToken", token)],
            1_700_000_000_000,
        )
        .unwrap();
        assert!(raw.contains("appToken=synthetic:opaque%26extra%3D9%2B%2F%253A%3F%23"));
        let url = Url::parse(&raw).unwrap();
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "appToken")
                .unwrap()
                .1,
            token
        );
        assert_eq!(
            url.query_pairs().filter(|(key, _)| key == "extra").count(),
            1
        );
    }

    #[test]
    fn official_single_share_preserves_file_identity_and_publisher() {
        let source = LibrarySource {
            source_id: "sample".into(),
            title: String::new(),
            share_url: "https://www.ilanzou.com/s/publicSample".into(),
            password: String::new(),
        };
        let response = json!({"code":200,"status":0,"list":[{"userId":456,"map":{"userName":"Publisher"},"shareDesc":"Description","fileList":[{"fileType":1,"fileId":789,"fileName":"actual.zip","fileSize":128,"fileDesc":"File description"}]}]});
        let share = PremiumShare::from_response(source, &response).unwrap();
        assert_eq!(
            share.folder.kind,
            super::super::model::LibrarySourceKind::SingleSoftware
        );
        assert_eq!(share.folder.publisher, "Publisher");
        assert_eq!(share.folder.items[0].title, "actual.zip");
        assert_eq!(share.folder.items[0].description, "File description");
        assert!(share.folder.items[0].url.contains("lanzou-file=789"));
    }

    #[test]
    fn folder_share_keeps_navigation_target_and_rejects_missing_list() {
        let source = LibrarySource {
            source_id: "folder".into(),
            title: String::new(),
            share_url: "https://www.ilanzou.com/s/publicFolder".into(),
            password: String::new(),
        };
        let response = json!({"code":200,"status":0,"list":[{"userId":456,"fileList":[{"fileType":2,"folderId":42,"folderName":"Real folder"}]}]});
        let share = PremiumShare::from_response(source.clone(), &response).unwrap();
        assert_eq!(share.folder.folder_id, "42");
        assert_eq!(share.folder.title, "Real folder");
        assert_eq!(
            share.folder.kind,
            super::super::model::LibrarySourceKind::Directory
        );
        assert!(PremiumShare::from_response(source, &json!({"code":200})).is_err());
    }

    #[test]
    fn premium_normalization_keeps_folder_and_file_selection() {
        let normalized = normalize_public_share_url(
            "http://ilanzou.com/s/publicFolder#lanzou-folder=42&lanzou-file=789",
            &SecurityPolicy::Production,
        )
        .unwrap();
        assert_eq!(
            normalized,
            "https://ilanzou.com/s/publicFolder#lanzou-folder=42&lanzou-file=789"
        );
        assert!(normalize_public_share_url(
            "https://ilanzou.com.attacker.test/s/publicFolder",
            &SecurityPolicy::Production
        )
        .is_err());
    }
}
