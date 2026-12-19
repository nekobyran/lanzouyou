use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    error::{CoreError, CoreResult},
    model::Command,
    operation::OperationHandle,
    premium::PremiumClient,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudProvider {
    Ordinary,
    Premium,
}

#[derive(Deserialize, Serialize)]
struct PremiumSession {
    token: String,
    uuid: String,
}

pub(crate) fn with_resource_url(mut value: Value) -> CoreResult<Value> {
    let share_url = value["shareUrl"]
        .as_str()
        .ok_or_else(|| CoreError::parse("分享响应缺少永久链接"))?;
    let mut url =
        reqwest::Url::parse(share_url).map_err(|_| CoreError::parse("永久分享链接格式无效"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CoreError::parse("永久分享链接协议无效"));
    }
    url.set_scheme("https")
        .map_err(|_| CoreError::parse("永久分享链接协议无效"))?;
    let password = value["password"].as_str().unwrap_or_default();
    if !password.is_empty() {
        let pairs = url
            .query_pairs()
            .filter(|(key, _)| !matches!(key.as_ref(), "pwd" | "password" | "code"))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(pairs)
            .append_pair("pwd", password);
    }
    value["resourceUrl"] = Value::String(url.to_string());
    Ok(value)
}

pub fn ordinary_command(command: Command) -> CoreResult<Command> {
    if matches!(
        &command,
        Command::Login { .. }
            | Command::RestoreSession { .. }
            | Command::Logout
            | Command::SessionInfo
            | Command::List { .. }
            | Command::MoveTargets
            | Command::Mkdir { .. }
            | Command::Rename { .. }
            | Command::Move { .. }
            | Command::Copy { .. }
            | Command::Delete { .. }
            | Command::ShareInfo { .. }
            | Command::GetDescription { .. }
            | Command::AccountCapabilities
            | Command::AccountSettings { .. }
            | Command::SetPassword { .. }
            | Command::SetDescription { .. }
            | Command::Upload { .. }
            | Command::UploadFragmented { .. }
            | Command::FragmentUploadPlan { .. }
            | Command::ProviderCapabilities
            | Command::UploadDirectory { .. }
            | Command::SetIcon { .. }
            | Command::ReplaceFile { .. }
            | Command::Download { .. }
            | Command::RecycleList
            | Command::RecycleRestore { .. }
            | Command::RecyclePurge { .. }
            | Command::RecycleEmpty
    ) {
        Ok(command)
    } else {
        Err(CoreError::invalid("该命令不属于云盘管理操作"))
    }
}

fn premium_root(id: &str) -> &str {
    if id == "-1" {
        "0"
    } else {
        id
    }
}

pub(crate) fn provider_capabilities(provider: CloudProvider) -> Value {
    match provider {
        CloudProvider::Ordinary => json!({
            "provider": "ordinary",
            "operations": [
                {
                    "id": "uploadFile",
                    "supported": true,
                    "options": {"compatibilityWrap": true}
                },
                {
                    "id": "uploadDirectory",
                    "supported": true,
                    "options": {"autoApkIcons": true, "compatibilityWrap": true}
                },
                {
                    "id": "uploadFragmented",
                    "supported": true,
                    "options": {
                        "modes": ["byte_split", "archive_volume"],
                        "splitStrategies": ["automatic", "parts", "part_bytes"]
                    }
                },
                {
                    "id": "setIcon",
                    "supported": true,
                    "options": {}
                },
                {
                    "id": "replaceFile",
                    "supported": true,
                    "options": {}
                }
            ],
            "uploadLimit": {
                "source": "account_capabilities.singleFileLimit",
                "autoFragmentDecision": "confirmed_account_limit"
            }
        }),
        CloudProvider::Premium => json!({
            "provider": "premium",
            "operations": [
                {
                    "id": "uploadFile",
                    "supported": true,
                    "options": {}
                },
                {
                    "id": "uploadDirectory",
                    "supported": true,
                    "options": {"autoApkIcons": false}
                },
                {
                    "id": "uploadFragmented",
                    "supported": true,
                    "options": {
                        "modes": ["byte_split", "archive_volume"],
                        "splitStrategies": ["automatic", "parts", "part_bytes"]
                    }
                },
                {
                    "id": "setIcon",
                    "supported": false,
                    "reasonCode": "fixed_icon_unavailable",
                    "message": "优享版驱动尚未接入固定图标"
                },
                {
                    "id": "replaceFile",
                    "supported": false,
                    "reasonCode": "replace_unavailable",
                    "message": "优享版驱动尚未接入整文件替换"
                }
            ],
            "transport": {
                "protocol": "qiniu_multipart",
                "partBytes": 8 * 1024 * 1024
            },
            "uploadLimit": {
                "source": "account_capabilities.singleFileLimit",
                "autoFragmentDecision": "confirmed_account_limit"
            }
        }),
    }
}

pub fn execute_premium(
    client: &mut PremiumClient,
    command: Command,
    operation: Option<&OperationHandle>,
) -> CoreResult<Value> {
    if let Some(operation) = operation {
        operation.check_cancelled()?;
    }
    match command {
        Command::Login { account, password } => {
            let value = client.login(&account, &password)?;
            let session: PremiumSession = serde_json::from_value(value)
                .map_err(|_| CoreError::parse("优享登录未返回完整会话"))?;
            let cookie = serde_json::to_string(&session)
                .map_err(|_| CoreError::parse("优享会话序列化失败"))?;
            Ok(json!({"cookie":cookie}))
        }
        Command::RestoreSession { cookie } => {
            let session: PremiumSession = serde_json::from_str(&cookie)
                .map_err(|_| CoreError::invalid("保存的优享会话格式无效"))?;
            client.restore(&session.token, Some(&session.uuid))?;
            Ok(client.session_info())
        }
        Command::SessionInfo => Ok(client.session_info()),
        Command::Logout => client.logout(),
        Command::List {
            folder_id,
            page,
            page_size,
        } => client.list(premium_root(&folder_id), page, page_size),
        Command::MoveTargets => {
            let mut items = Vec::new();
            let mut page = 1;
            loop {
                let value = client.list("0", page, 100)?;
                let rows = value["items"]
                    .as_array()
                    .ok_or_else(|| CoreError::parse("优享目录响应缺少文件列表"))?;
                items.extend(rows.iter().filter(|item| item["isFolder"] == true).cloned());
                if value["hasMore"] != true {
                    break;
                }
                page += 1;
            }
            Ok(json!({"items":items}))
        }
        Command::Mkdir {
            parent_id,
            name,
            description,
        } => client.mkdir(premium_root(&parent_id), &name, &description),
        Command::Rename {
            id,
            is_folder,
            name,
        } => client.rename(&id, is_folder, &name),
        Command::Move {
            id,
            is_folder,
            target_id,
        } => client.move_item(&id, is_folder, premium_root(&target_id)),
        Command::Copy {
            id,
            is_folder,
            target_id,
            temp_dir,
            ..
        } => client.copy_item(&id, is_folder, premium_root(&target_id), &temp_dir),
        Command::Delete { id, is_folder } => client.delete_item(&id, is_folder),
        Command::ShareInfo { id, is_folder } => client.share_info(&id, is_folder),
        Command::GetDescription { id, is_folder } => client.get_description(&id, is_folder),
        Command::SetPassword {
            id,
            is_folder,
            password,
        } => client.set_password(&id, is_folder, &password),
        Command::SetDescription {
            id,
            is_folder,
            description,
        } => client.set_description(&id, is_folder, &description),
        Command::Upload {
            folder_id,
            path,
            compat_wrap,
            ..
        } => {
            if compat_wrap {
                return Err(CoreError::new(
                    "compat_wrap_unavailable",
                    "优享版上传不使用普通版兼容包尾",
                    false,
                ));
            }
            client.upload_with_operation(premium_root(&folder_id), &path, operation)
        }
        Command::UploadDirectory {
            folder_id,
            path,
            compat_wrap,
            kind,
            auto_apk_icons,
            operation_id: _,
        } => client.upload_directory(
            premium_root(&folder_id),
            &path,
            compat_wrap,
            kind,
            auto_apk_icons,
            operation,
        ),
        Command::ProviderCapabilities => Ok(provider_capabilities(CloudProvider::Premium)),
        Command::UploadFragmented {
            folder_id,
            path,
            mode,
            split,
            checkpoint_directory,
            ..
        } => crate::fragment_management::upload_fragmented(
            client,
            premium_root(&folder_id),
            &path,
            mode,
            &split,
            operation,
            &checkpoint_directory,
        ),
        Command::FragmentUploadPlan { path, mode, split } => serde_json::to_value(
            crate::fragment_management::fragment_upload_plan(client, &path, mode, &split)?,
        )
        .map_err(|_| CoreError::new("internal_error", "分片上传计划序列化失败", false)),
        Command::Download {
            id,
            name,
            destination,
            ..
        } => client.download_to(&id, name.as_deref(), &destination, operation),
        Command::RecycleList => {
            let mut items = Vec::new();
            let mut page = 1;
            loop {
                let value = client.recycle_list(page, 100)?;
                let rows = value["items"]
                    .as_array()
                    .ok_or_else(|| CoreError::parse("优享回收站响应缺少文件列表"))?;
                items.extend(rows.iter().cloned());
                if value["hasMore"] != true {
                    break;
                }
                page += 1;
            }
            Ok(json!({"items":items}))
        }
        Command::RecycleRestore { id, is_folder } => client.recycle_restore(&id, is_folder),
        Command::RecyclePurge { id, is_folder } => client.recycle_purge(&id, is_folder),
        Command::RecycleEmpty => client.recycle_empty(),
        Command::AccountCapabilities => client.account_capabilities(),
        Command::AccountSettings { command } => client.settings_action(
            serde_json::from_value(command)
                .map_err(|_| CoreError::invalid("优享版设置指令无效"))?,
        ),
        _ => Err(CoreError::new(
            "unsupported",
            "当前优享驱动尚未接入该操作",
            false,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_resource_link_keeps_access_code_and_file_selection() {
        let value = with_resource_url(json!({
            "shareUrl":"https://www.ilanzou.com/s/resource#lanzou-file=12",
            "password":"synthetic & code"
        }))
        .unwrap();
        let url = reqwest::Url::parse(value["resourceUrl"].as_str().unwrap()).unwrap();
        assert_eq!(
            url.query_pairs().find(|(key, _)| key == "pwd").unwrap().1,
            "synthetic & code"
        );
        assert_eq!(url.fragment(), Some("lanzou-file=12"));
        assert_eq!(
            value["shareUrl"],
            "https://www.ilanzou.com/s/resource#lanzou-file=12"
        );
        let readable = with_resource_url(
            json!({"shareUrl":"https://www.lanzouw.com/iResource","password":""}),
        )
        .unwrap();
        assert_eq!(readable["resourceUrl"], "https://www.lanzouw.com/iResource");
    }

    #[test]
    fn provider_root_is_normalized_without_changing_remote_ids() {
        assert_eq!(premium_root("-1"), "0");
        assert_eq!(premium_root("427"), "427");
    }

    #[test]
    fn provider_wrapper_cannot_reenter_the_dispatcher() {
        let command = Command::Cloud {
            provider: CloudProvider::Premium,
            command: Box::new(Command::Logout),
        };
        assert!(ordinary_command(command).is_err());
    }

    #[test]
    fn premium_capabilities_mark_real_upload_support_and_closed_gaps() {
        let capabilities = provider_capabilities(CloudProvider::Premium);
        let operations = capabilities["operations"].as_array().unwrap();
        let operation = |id: &str| {
            operations
                .iter()
                .find(|item| item["id"] == id)
                .unwrap_or_else(|| panic!("missing capability {id}"))
        };

        assert_eq!(operation("uploadFile")["supported"], true);
        assert_eq!(operation("uploadDirectory")["supported"], true);
        assert_eq!(
            operation("uploadDirectory")["options"]["autoApkIcons"],
            false
        );
        assert_eq!(operation("uploadFragmented")["supported"], true);
        assert_eq!(operation("setIcon")["supported"], false);
        assert_eq!(
            operation("uploadFragmented")["options"]["splitStrategies"],
            json!(["automatic", "parts", "part_bytes"])
        );
        assert_eq!(capabilities["transport"]["partBytes"], 8 * 1024 * 1024);
    }

    #[test]
    fn ordinary_capabilities_keep_fragment_directory_and_icon_actions() {
        let capabilities = provider_capabilities(CloudProvider::Ordinary);
        let operations = capabilities["operations"].as_array().unwrap();
        for id in [
            "uploadFile",
            "uploadDirectory",
            "uploadFragmented",
            "setIcon",
        ] {
            let operation = operations.iter().find(|item| item["id"] == id).unwrap();
            assert_eq!(operation["supported"], true, "{id}");
        }
        assert_eq!(
            capabilities["uploadLimit"]["source"],
            "account_capabilities.singleFileLimit"
        );
    }
}
