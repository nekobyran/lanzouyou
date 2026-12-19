use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PremiumLoginResponse {
    pub code: i32,
    #[serde(default)]
    pub msg: String,
    #[serde(default)]
    pub data: Option<PremiumLoginData>,
    #[serde(default, rename = "appToken")]
    pub root_app_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PremiumLoginData {
    #[serde(default, rename = "appToken")]
    pub app_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PremiumApiResponse<T> {
    pub code: i32,
    #[serde(default)]
    pub msg: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub data: Option<T>,
    #[serde(default)]
    pub map: Option<T>,
    #[serde(default)]
    pub list: Option<Vec<PremiumRawListItem>>,
    #[serde(default)]
    pub total: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
    #[serde(default, rename = "totalPage")]
    pub total_page: Option<u32>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PremiumUserInfoMap {
    #[serde(default, rename = "isVip")]
    pub is_vip: Option<serde_json::Value>,
    #[serde(default, rename = "vipExpire")]
    pub vip_expire: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PremiumAccountMap {
    #[serde(default, rename = "userId")]
    pub user_id: Option<serde_json::Value>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default, rename = "vipSize")]
    pub vip_size: Option<serde_json::Value>,
    #[serde(default, rename = "totalSize")]
    pub total_size: Option<serde_json::Value>,
    #[serde(default, rename = "rewardSize")]
    pub reward_size: Option<serde_json::Value>,
    #[serde(default, rename = "usedSize")]
    pub used_size: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PremiumRawListItem {
    #[serde(default, rename = "fileType")]
    pub file_type: i32,
    #[serde(default, rename = "folderId")]
    pub folder_id: Option<serde_json::Value>,
    #[serde(default, rename = "folderName")]
    pub folder_name: Option<String>,
    #[serde(default, rename = "folderDesc")]
    pub folder_desc: Option<String>,
    #[serde(default, rename = "fileId")]
    pub file_id: Option<serde_json::Value>,
    #[serde(default, rename = "fileName")]
    pub file_name: Option<String>,
    #[serde(default, rename = "fileDesc")]
    pub file_desc: Option<String>,
    #[serde(default, rename = "fileSize")]
    pub file_size: Option<serde_json::Value>,
    #[serde(default, rename = "updTime")]
    pub upd_time: Option<String>,
    #[serde(default, rename = "addTime")]
    pub add_time: Option<String>,
}
