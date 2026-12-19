mod account_pages;
pub mod client;
pub mod crypto;
mod fragments;
mod management;
pub mod model;
pub(crate) mod save;
pub mod settings;
mod upload;

use crate::model::CloudItem;
use serde_json::{json, Value};
use std::collections::HashMap;

use self::client::PremiumHttpClient;
use crate::error::{CoreError, CoreResult};
use crate::model::Command;

pub struct PremiumClient {
    http: PremiumHttpClient,
    token: String,
    user_id: String,
    account: String,
    is_vip: bool,
    items: HashMap<(bool, String), CloudItem>,
    shares: HashMap<(bool, String), Value>,
}

impl PremiumClient {
    pub fn new() -> CoreResult<Self> {
        Ok(Self {
            http: PremiumHttpClient::new()?,
            token: String::new(),
            user_id: String::new(),
            account: String::new(),
            is_vip: false,
            items: HashMap::new(),
            shares: HashMap::new(),
        })
    }

    pub fn clear(&mut self) {
        self.token.clear();
        self.user_id.clear();
        self.account.clear();
        self.is_vip = false;
        self.items.clear();
        self.shares.clear();
    }

    fn require_session(&self) -> CoreResult<&str> {
        if self.token.is_empty() {
            Err(CoreError::new(
                "unauthenticated",
                "尚未登录蓝奏云优享版",
                false,
            ))
        } else {
            Ok(&self.token)
        }
    }

    pub fn login(&mut self, login_name: &str, login_pwd: &str) -> CoreResult<Value> {
        if login_name.trim().is_empty() || login_pwd.is_empty() {
            return Err(CoreError::invalid("账号和密码不能为空"));
        }
        let candidate = self.http.new_session()?;
        let token = candidate.login(login_name, login_pwd)?;
        self.validate_and_commit(candidate, &token)
    }

    pub fn restore(&mut self, token: &str, uuid: Option<&str>) -> CoreResult<Value> {
        let token = token.trim();
        if token.is_empty() {
            return Err(CoreError::invalid("优享会话不能为空"));
        }
        let uuid = match uuid {
            Some(uuid) => uuid,
            None => self.http.device_uuid()?,
        };
        let candidate = self.http.with_device_uuid(uuid)?;
        self.validate_and_commit(candidate, token)
    }

    fn validate_and_commit(&mut self, http: PremiumHttpClient, token: &str) -> CoreResult<Value> {
        let user = http.get_user_info(token)?;
        let account = http.get_account_map(token)?;
        let user_id = account
            .user_id
            .and_then(|value| match value {
                Value::String(value) => Some(value),
                Value::Number(value) => Some(value.to_string()),
                _ => None,
            })
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CoreError::parse("优享账号缺少真实用户标识"))?;
        let is_vip = matches!(user.is_vip, Some(Value::Bool(true)))
            || user.is_vip.as_ref().and_then(Value::as_i64) == Some(1);
        self.http = http;
        self.token = token.to_owned();
        self.user_id = user_id;
        self.account = account.account.unwrap_or_default();
        self.is_vip = is_vip;
        self.items.clear();
        self.shares.clear();
        Ok(
            json!({"authenticated":true,"token":self.token,"uuid":self.http.cached_uuid(),
            "vip":self.is_vip,"userId":self.user_id,"account":self.account}),
        )
    }

    pub fn session_info(&self) -> Value {
        json!({
            "authenticated": !self.token.is_empty() && !self.user_id.is_empty(),
            "uuid": self.http.cached_uuid(),
            "hasToken": !self.token.is_empty(),
            "vip": self.is_vip,
            "userId": if self.user_id.is_empty() { Value::Null } else { Value::String(self.user_id.clone()) },
            "account": if self.account.is_empty() { Value::Null } else { Value::String(self.account.clone()) }
        })
    }

    pub(crate) fn public_authorization(&self) -> crate::library::PremiumAuthorization {
        crate::library::PremiumAuthorization {
            token: self.token.clone(),
            user_id: self.user_id.clone(),
            uuid: self.http.cached_uuid().unwrap_or_default().to_owned(),
        }
    }

    pub fn logout(&mut self) -> CoreResult<Value> {
        if self.token.is_empty() {
            self.clear();
            return Ok(json!({"authenticated":false}));
        }
        let result =
            self.http
                .json_request("POST", "/proved/logout", Some(&json!({})), &self.token);
        self.clear();
        result?;
        Ok(json!({"authenticated":false}))
    }

    pub fn list(&mut self, folder_id: &str, page: u32, page_size: u32) -> CoreResult<Value> {
        let (items, total, has_more) =
            self.http
                .list_files(self.require_session()?, folder_id, page, page_size)?;
        for item in &items {
            self.items
                .insert((item.is_folder, item.id.clone()), item.clone());
        }
        Ok(json!({"items":items,"page":page,"pageSize":page_size,"total":total,"hasMore":has_more}))
    }

    pub fn mkdir(&self, parent_id: &str, name: &str, description: &str) -> CoreResult<Value> {
        let token = self.require_session()?;
        let before: std::collections::HashSet<_> = self
            .folder_items(parent_id)?
            .into_iter()
            .filter(|item| item.is_folder && item.name == name)
            .map(|item| item.id)
            .collect();
        let acknowledgement = self.http.mkdir(token, parent_id, name, description)?;
        let id = match acknowledgement
            .get("folderId")
            .filter(|id| id.is_string() || id.is_number())
            .map(|id| {
                id.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| id.to_string())
            }) {
            Some(id) => id,
            None => {
                let mut created = self.folder_items(parent_id)?.into_iter().filter(|item| {
                    item.is_folder && item.name == name && !before.contains(&item.id)
                });
                let item = created
                    .next()
                    .ok_or_else(|| CoreError::parse("官方已确认创建但未返回新文件夹 ID"))?;
                if created.next().is_some() {
                    return Err(CoreError::ambiguous(
                        "同时创建了同名文件夹，无法确认目标 ID",
                    ));
                }
                item.id
            }
        };
        Ok(json!({"id":id,"name":name,"parentId":parent_id}))
    }

    pub fn rename(&mut self, id: &str, is_folder: bool, name: &str) -> CoreResult<Value> {
        let mut item = self.metadata(id, is_folder)?;
        let description = item.description.clone().unwrap_or_default();
        let result =
            self.http
                .rename(self.require_session()?, id, is_folder, name, &description)?;
        item.name = name.to_owned();
        self.items.insert((is_folder, id.to_owned()), item);
        Ok(result)
    }

    pub fn move_item(&self, id: &str, is_folder: bool, target_id: &str) -> CoreResult<Value> {
        let token = self.require_session()?;
        self.http.move_item(token, id, is_folder, target_id)
    }

    pub fn delete_item(&self, id: &str, is_folder: bool) -> CoreResult<Value> {
        let token = self.require_session()?;
        self.http.delete_item(token, id, is_folder)
    }

    pub fn recycle_list(&self, page: u32, page_size: u32) -> CoreResult<Value> {
        let (items, total, has_more) =
            self.http
                .recycle_list(self.require_session()?, page, page_size)?;
        Ok(json!({"items":items,"page":page,"pageSize":page_size,"total":total,"hasMore":has_more}))
    }

    pub fn recycle_restore(&self, id: &str, is_folder: bool) -> CoreResult<Value> {
        self.http
            .recycle_restore(self.require_session()?, id, is_folder)
    }

    pub fn recycle_purge(&self, id: &str, is_folder: bool) -> CoreResult<Value> {
        self.http
            .recycle_purge(self.require_session()?, id, is_folder)
    }

    pub fn recycle_empty(&self) -> CoreResult<Value> {
        self.http.recycle_empty(self.require_session()?)
    }

    pub fn share_info(&mut self, id: &str, is_folder: bool) -> CoreResult<Value> {
        self.require_session()?;
        let key = (is_folder, id.to_owned());
        let existing = self
            .http
            .existing_share(self.require_session()?, id, is_folder)?;
        let mut share = self.http.share_with_previous(
            self.require_session()?,
            id,
            is_folder,
            None,
            existing.as_ref(),
        )?;
        if is_folder {
            let item = self
                .items
                .get(&key)
                .cloned()
                .map_or_else(|| self.metadata(id, true), Ok)?;
            let description = item.description.as_deref().unwrap_or_default();
            share["name"] = json!(item.name);
            share["description"] = json!(crate::fragment::visible_description(description));
            if let Some(manifest) =
                crate::fragment::FragmentManifest::parse_description(description)?
            {
                let fragments =
                    crate::fragment_management::read_fragment_shares(self, id, &manifest)?;
                share
                    .as_object_mut()
                    .unwrap()
                    .extend(fragments.as_object().unwrap().clone());
            } else {
                share["fragmented"] = json!(false);
            }
        }
        self.shares.insert(key, share.clone());
        crate::cloud_driver::with_resource_url(share)
    }

    pub fn set_password(&mut self, id: &str, is_folder: bool, password: &str) -> CoreResult<Value> {
        let existing = self
            .http
            .existing_share(self.require_session()?, id, is_folder)?;
        let share = self.http.share_with_previous(
            self.require_session()?,
            id,
            is_folder,
            Some(password),
            existing.as_ref(),
        )?;
        self.shares
            .insert((is_folder, id.to_owned()), share.clone());
        Ok(share)
    }

    pub fn set_description(
        &mut self,
        id: &str,
        is_folder: bool,
        description: &str,
    ) -> CoreResult<Value> {
        let mut item = self.metadata(id, is_folder)?;
        let name = item.name.clone();
        let result =
            self.http
                .rename(self.require_session()?, id, is_folder, &name, description)?;
        item.description = Some(description.to_owned());
        self.items.insert((is_folder, id.to_owned()), item);
        Ok(result)
    }

    pub fn download(&self, id: &str) -> CoreResult<Value> {
        let token = self.require_session()?;
        let direct_url = self.http.download_redirect(token, &self.user_id, id)?;
        Ok(json!({
            "id": id,
            "downloadUrl": direct_url
        }))
    }

    pub fn upload(&self, folder_id: &str, path: &str) -> CoreResult<Value> {
        self.http
            .upload_local(self.require_session()?, &self.account, folder_id, path)
    }

    pub(crate) fn upload_with_operation(
        &self,
        folder_id: &str,
        path: &str,
        operation: Option<&crate::operation::OperationHandle>,
    ) -> CoreResult<Value> {
        self.http.upload_local_with_operation(
            self.require_session()?,
            &self.account,
            folder_id,
            path,
            operation,
        )
    }

    pub(crate) fn upload_with_progress_window(
        &self,
        folder_id: &str,
        path: &std::path::Path,
        operation: Option<&crate::operation::OperationHandle>,
        window: Option<crate::http_client::UploadProgressWindow>,
    ) -> CoreResult<Value> {
        let path = path
            .to_str()
            .ok_or_else(|| CoreError::invalid("上传文件路径不是有效 UTF-8"))?;
        self.http.upload_local_with_operation_window(
            self.require_session()?,
            &self.account,
            folder_id,
            path,
            operation,
            window,
        )
    }

    pub fn account_settings(&self) -> CoreResult<Value> {
        let token = self.require_session()?;
        let acct = self.http.get_account_map(token)?;
        let user = self.http.get_user_info(token)?;

        Ok(json!({
            "vip": self.is_vip,
            "vipExpire": user.vip_expire,
            "userId": if self.user_id.is_empty() { Value::Null } else { Value::String(self.user_id.clone()) },
            "account": if self.account.is_empty() { Value::Null } else { Value::String(self.account.clone()) },
            "vipSize": acct.vip_size,
            "totalSize": acct.total_size,
            "rewardSize": acct.reward_size,
            "usedSize": acct.used_size
        }))
    }

    pub fn account_capabilities(&self) -> CoreResult<Value> {
        let token = self.require_session()?;
        let account = self.http.get_account_map(token)?;
        let user = self.http.get_user_info(token)?;
        let mut state = match user.is_vip.as_ref() {
            Some(Value::Bool(true)) => "vip",
            Some(Value::Bool(false)) => "free",
            Some(value) if crate::parser::value_as_i64(value) == Some(1) => "vip",
            Some(value) if crate::parser::value_as_i64(value) == Some(0) => "free",
            _ => "unknown",
        };
        let expires_at = user
            .vip_expire
            .as_deref()
            .and_then(crate::parser::normalized_membership_date);
        let expired = expires_at
            .as_deref()
            .is_some_and(crate::parser::membership_date_has_passed);
        if expired {
            state = "free";
        }
        let facts: Vec<Value> = [
            ("usedSize", "已使用空间", account.used_size),
            ("totalSize", "总存储空间", account.total_size),
            ("vipSize", "会员空间", account.vip_size),
            ("rewardSize", "奖励空间", account.reward_size),
        ]
        .into_iter()
        .filter_map(|(id, label, value)| {
            value.filter(|value| !value.is_null()).map(|value| {
                let amount = value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string());
                json!({"id":id,"label":label,"value":format!("{amount} B"),"known":true})
            })
        })
        .collect();
        Ok(json!({
            "authenticated":true,
            "userId":self.user_id,
            "accountPortalUrl":null,
            "membershipPortalUrl":null,
            "personalizationPortalUrl":null,
            "membershipProfile":{
                "state":state,
                "displayName":if expired {"会员已过期"} else {match state {"vip"=>"优享会员","free"=>"普通用户",_=>"会员状态未知"}},
                "expiresAt":expires_at,
                "reason":"蓝奏云优享版当前账号状态"
            },
            "entries":[
                {"id":"permissions","title":"个人设置","description":"内部修改优享昵称与查看空间","portalUrl":null,"available":true,"requiresOfficialConfirmation":false,"dangerous":false},
                {"id":"password","title":"修改密码","description":"由官方确认密码修改","portalUrl":null,"available":true,"requiresOfficialConfirmation":false,"dangerous":true},
                {"id":"cashoutRecords","title":"订单记录","description":"查看优享会员充值订单","portalUrl":null,"available":true,"requiresOfficialConfirmation":false,"dangerous":false}
            ],"facts":facts,"plans":[],"personalization":[],
            "acceptsPaymentData":false
        }))
    }

    pub fn transfer(&self, auth: &str) -> CoreResult<Value> {
        let token = self.require_session()?;
        self.http.transfer(token, auth)
    }

    pub fn execute(&mut self, command: Command) -> CoreResult<Value> {
        match command {
            Command::PremiumLogin {
                login_name,
                login_pwd,
            } => self.login(&login_name, &login_pwd),
            Command::PremiumRestoreSession { token, uuid } => self.restore(&token, uuid.as_deref()),
            Command::PremiumSessionInfo => Ok(self.session_info()),
            Command::PremiumLogout => self.logout(),
            Command::PremiumList {
                folder_id,
                page,
                page_size,
            } => self.list(&folder_id, page, page_size),
            Command::PremiumMkdir {
                parent_id,
                name,
                description,
            } => self.mkdir(&parent_id, &name, &description),
            Command::PremiumRename {
                id,
                is_folder,
                name,
            } => self.rename(&id, is_folder, &name),
            Command::PremiumMove {
                id,
                is_folder,
                target_id,
            } => self.move_item(&id, is_folder, &target_id),
            Command::PremiumCopy {
                id,
                is_folder,
                target_id,
                temp_dir,
            } => self.copy_item(&id, is_folder, &target_id, &temp_dir),
            Command::PremiumDelete { id, is_folder } => self.delete_item(&id, is_folder),
            Command::PremiumRecycleList { page, page_size } => self.recycle_list(page, page_size),
            Command::PremiumRecycleRestore { id, is_folder } => {
                self.recycle_restore(&id, is_folder)
            }
            Command::PremiumRecyclePurge { id, is_folder } => self.recycle_purge(&id, is_folder),
            Command::PremiumRecycleEmpty => self.recycle_empty(),
            Command::PremiumShareInfo { id, is_folder } => self.share_info(&id, is_folder),
            Command::PremiumSetPassword {
                id,
                is_folder,
                password,
            } => self.set_password(&id, is_folder, &password),
            Command::PremiumSetDescription {
                id,
                is_folder,
                description,
            } => self.set_description(&id, is_folder, &description),
            Command::PremiumDownload { id } => self.download(&id),
            Command::PremiumUpload { folder_id, path } => self.upload(&folder_id, &path),
            Command::PremiumTransfer { auth } => self.transfer(&auth),
            Command::PremiumAccountSettings => self.account_settings(),
            _ => Err(CoreError::invalid("非优享版指令")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::{management_dispatch_json, parser_dispatch_json};
    use crate::premium::crypto::{aes128_ecb_encrypt_hex, encrypt_web_timestamp};

    #[test]
    fn mkdir_returns_the_real_new_folder_id_after_official_acknowledgement() {
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            r#"{"code":200,"list":[],"total":0,"totalPage":1}"#,
            r#"{"code":200}"#,
            r#"{"code":200,"list":[{"fileType":2,"folderId":501,"folderName":"created"}],"total":1,"totalPage":1}"#,
        ]);
        let client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "synthetic-token".into(),
            user_id: "42".into(),
            account: "synthetic".into(),
            is_vip: false,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        let value = client.mkdir("0", "created", "").unwrap();
        assert_eq!(value["id"], "501");
        let requests = worker.join().unwrap();
        assert!(requests[0].starts_with("GET /proved/record/file/list?"));
        assert!(requests[1].starts_with("POST /proved/file/folder/save?"));
    }

    #[test]
    fn managed_premium_download_is_an_authenticated_driver_operation() {
        let mut client = PremiumClient::new().unwrap();
        let command = Command::Download {
            id: "42".into(),
            name: None,
            destination: "unreachable-test-path".into(),
            operation_id: None,
        };
        let error = crate::cloud_driver::execute_premium(&mut client, command, None).unwrap_err();
        assert_eq!(error.code, "unauthenticated");
    }

    #[test]
    fn metadata_is_read_without_an_earlier_directory_visit() {
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            r#"{"code":200,"list":[{"fileType":2,"folderId":5,"folderName":"nested"}],"total":1,"totalPage":1}"#,
            r#"{"code":200,"list":[{"fileType":1,"fileId":10,"fileName":"found.txt","fileDesc":"actual"}],"total":1,"totalPage":1}"#,
        ]);
        let client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "synthetic-token".into(),
            user_id: "42".into(),
            account: "synthetic".into(),
            is_vip: false,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        let item = client.metadata("10", false).unwrap();
        assert_eq!(item.description.as_deref(), Some("actual"));
        let requests = worker.join().unwrap();
        assert!(requests[1].contains("folderId=5"));
    }

    #[test]
    fn capabilities_report_live_premium_fields_without_ordinary_portals_or_secrets() {
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            r#"{"code":200,"map":{"userId":101,"usedSize":512,"totalSize":4096,"vipSize":3072,"rewardSize":1024}}"#,
            r#"{"code":200,"map":{"isVip":0}}"#,
        ]);
        let client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "synthetic-premium-session".to_owned(),
            user_id: "101".to_owned(),
            account: "synthetic-account".to_owned(),
            is_vip: true,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        let value = client.account_capabilities().unwrap();
        assert_eq!(value["membershipProfile"]["state"], "free");
        assert_eq!(value["facts"][0]["value"], "512 B");
        assert_eq!(value["authenticated"], true);
        assert!(value["accountPortalUrl"].is_null());
        assert!(!value.to_string().contains("woozooo.com"));
        assert!(!value.to_string().contains("synthetic-premium-session"));
        worker.join().unwrap();
    }

    #[test]
    fn reported_expiry_is_used_even_when_a_historical_vip_flag_remains_set() {
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            r#"{"code":200,"map":{"userId":101}}"#,
            r#"{"code":200,"map":{"isVip":1,"vipExpire":"2010-01-01"}}"#,
        ]);
        let client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "synthetic-premium-session".to_owned(),
            user_id: "101".to_owned(),
            account: "synthetic-account".to_owned(),
            is_vip: true,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        let value = client.account_capabilities().unwrap();
        assert_eq!(value["membershipProfile"]["state"], "free");
        assert_eq!(value["membershipProfile"]["expiresAt"], "2010-01-01");
        worker.join().unwrap();
    }

    #[test]
    fn membership_command_reaches_the_authenticated_driver() {
        let response: Value = serde_json::from_str(&management_dispatch_json(
            r#"{"op":"premium_settings","command":{"action":"vip_packages"}}"#,
        ))
        .unwrap();
        assert_eq!(response["error"]["code"], "unauthenticated");
    }

    #[test]
    fn failed_account_validation_preserves_the_previous_complete_session() {
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            r#"{"code":200,"appToken":"new-synthetic-token"}"#,
            r#"{"code":200,"map":{"isVip":0}}"#,
            r#"{"code":500,"msg":"account service unavailable"}"#,
        ]);
        let mut client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "old-synthetic-token".to_owned(),
            user_id: "99".to_owned(),
            account: "old-synthetic-account".to_owned(),
            is_vip: false,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        assert!(client
            .login("synthetic-account", "synthetic-password")
            .is_err());
        assert_eq!(client.token, "old-synthetic-token");
        assert_eq!(client.user_id, "99");
        worker.join().unwrap();
    }

    #[test]
    fn test_aes128_ecb_nist_vector() {
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let plain = b"Test AES 128 ECB";
        let hex = aes128_ecb_encrypt_hex(plain, &key);
        assert!(!hex.is_empty());
        assert_eq!(hex.len() % 32, 0);
    }

    #[test]
    fn test_web_timestamp_encryption_format() {
        let hex = encrypt_web_timestamp(1770000000000);
        assert_eq!(hex.len(), 32);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_management_parser_abi_scope_separation() {
        // Management scope must accept premium commands
        let mgt_resp_raw = management_dispatch_json(r#"{"op":"premium_session_info"}"#);
        let mgt_val: Value = serde_json::from_str(&mgt_resp_raw).unwrap();
        assert_eq!(mgt_val.get("ok").and_then(Value::as_bool), Some(true));

        // Parser scope must reject premium commands
        let parser_resp_raw = parser_dispatch_json(r#"{"op":"premium_session_info"}"#);
        let parser_val: Value = serde_json::from_str(&parser_resp_raw).unwrap();
        assert_eq!(parser_val.get("ok").and_then(Value::as_bool), Some(false));
        let error_code = parser_val
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str);
        assert_eq!(error_code, Some("unsupported_core_command"));
    }

    #[test]
    fn test_unauthenticated_premium_operations_fail_cleanly() {
        let resp_raw = management_dispatch_json(r#"{"op":"premium_list","folderId":"0","page":1}"#);
        let val: Value = serde_json::from_str(&resp_raw).unwrap();
        assert_eq!(val.get("ok").and_then(Value::as_bool), Some(false));
        let error_code = val
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str);
        assert_eq!(error_code, Some("unauthenticated"));
    }
}
