use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::blocking::{Body, Response};
use serde_json::{json, Value};
use time::OffsetDateTime;

use super::client::PremiumHttpClient;
use crate::error::{CoreError, CoreResult};
use crate::{
    http_client::{ProgressReader, UploadProgressWindow},
    operation::OperationHandle,
};

const PART_BYTES: usize = 8 * 1024 * 1024;
static UPLOAD_OBJECT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn upload_object_key(account: &str, now: OffsetDateTime) -> String {
    let millis = now.unix_timestamp_nanos() / 1_000_000;
    let sequence = UPLOAD_OBJECT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "disk/{:04}/{:02}/{:02}/{account}/{millis}-{sequence}.rar",
        now.year(),
        now.month() as u8,
        now.day()
    )
}

impl PremiumHttpClient {
    pub fn upload_local(
        &self,
        token: &str,
        account: &str,
        folder_id: &str,
        path: &str,
    ) -> CoreResult<Value> {
        self.upload_local_with_operation(token, account, folder_id, path, None)
    }

    pub(crate) fn upload_local_with_operation(
        &self,
        token: &str,
        account: &str,
        folder_id: &str,
        path: &str,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<Value> {
        self.upload_local_with_operation_window(token, account, folder_id, path, operation, None)
    }

    pub(crate) fn upload_local_with_operation_window(
        &self,
        token: &str,
        account: &str,
        folder_id: &str,
        path: &str,
        operation: Option<&OperationHandle>,
        window: Option<UploadProgressWindow>,
    ) -> CoreResult<Value> {
        if let Some(operation) = operation {
            operation.wait_for_transfer()?;
            if window.is_none() {
                operation.set_total_units(1);
            }
        }
        let mut file = File::open(path).map_err(CoreError::io)?;
        let metadata = file.metadata().map_err(CoreError::io)?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(CoreError::invalid("待上传文件必须是非空普通文件"));
        }
        if let Some(operation) = operation {
            match window {
                Some(UploadProgressWindow::Sequential {
                    base_bytes,
                    total_bytes,
                }) => operation.set_transfer_progress(
                    base_bytes,
                    total_bytes.max(base_bytes.saturating_add(metadata.len())),
                ),
                Some(UploadProgressWindow::Shared) => {}
                None => operation.set_transfer_progress(0, metadata.len()),
            }
        }
        let name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| CoreError::invalid("上传文件名无效"))?;
        // Request a fresh transfer. No fabricated content digest or instant-upload claim.
        let request = json!({"fileName":name,"type":1,"fileSize":metadata.len().div_ceil(1024).max(1),"folderId":folder_id,"fileId":""});
        let granted = self.json_request("POST", "/proved/7n/getUpToken", Some(&request), token)?;
        let up_token = granted["upToken"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| CoreError::parse("官方未授予普通文件上传令牌"))?;
        if up_token == "-1" {
            if let Some(operation) = operation {
                operation.check_cancelled()?;
                finish_upload_progress(operation, metadata.len(), window);
            }
            return upload_result(&granted["map"], metadata.len());
        }
        let (access, bucket) = upload_scope(up_token)?;
        let host = self.upload_host(&access, &bucket)?;
        let now = OffsetDateTime::now_utc().to_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap());
        let key = upload_object_key(account, now);
        let object = URL_SAFE_NO_PAD.encode(key.as_bytes());
        let base = format!("{host}/buckets/{bucket}/objects/{object}/uploads");
        let authorization = format!("UpToken {up_token}");
        let started = qiniu_response(
            self.client
                .post(&base)
                .header("Authorization", &authorization)
                .send()
                .map_err(CoreError::from_reqwest)?,
        )?;
        let upload_id = started["uploadId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| CoreError::parse("七牛未返回上传任务标识"))?;
        let upload_url = format!("{base}/{upload_id}");
        let mut parts = Vec::new();
        let mut remaining = metadata.len();
        let mut part_number = 1;
        while remaining > 0 {
            if let Some(operation) = operation {
                operation.wait_for_transfer()?;
            }
            let length = remaining.min(PART_BYTES as u64) as usize;
            let mut bytes = vec![0; length];
            file.read_exact(&mut bytes).map_err(CoreError::io)?;
            let part = qiniu_response(
                self.client
                    .put(format!("{upload_url}/{part_number}"))
                    .header("Authorization", &authorization)
                    .header("Content-Type", "application/octet-stream")
                    .timeout(Duration::from_secs(900))
                    .body(Body::sized(
                        ProgressReader::new(std::io::Cursor::new(bytes), operation.cloned()),
                        length as u64,
                    ))
                    .send()
                    .map_err(|error| {
                        if operation.is_some_and(OperationHandle::is_cancellation_requested) {
                            CoreError::cancelled()
                        } else {
                            CoreError::from_reqwest(error)
                        }
                    })?,
            )?;
            let etag = part["etag"]
                .as_str()
                .filter(|tag| !tag.is_empty())
                .ok_or_else(|| CoreError::parse("七牛未确认上传分片"))?;
            parts.push(json!({"etag":etag,"partNumber":part_number}));
            remaining -= length as u64;
            part_number += 1;
        }
        if let Some(operation) = operation {
            operation.wait_for_transfer()?;
        }
        let completed = qiniu_response(
            self.client
                .post(&upload_url)
                .header("Authorization", &authorization)
                .json(&json!({"parts":parts,"fname":name}))
                .send()
                .map_err(CoreError::from_reqwest)?,
        )?;
        let callback = completed["token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| CoreError::parse("七牛未返回官方入库确认令牌"))?;
        let browser_time = time::format_description::parse_borrowed::<1>(
            "[weekday repr:short] [month repr:short] [day] [year] [hour]:[minute]:[second] GMT+0000 (UTC)",
        )
        .map_err(|_| CoreError::parse("上传确认时间无效"))?;
        let callback_time = OffsetDateTime::now_utc()
            .format(&browser_time)
            .map_err(|_| CoreError::parse("上传确认时间无效"))?;
        let mut callback_url =
            reqwest::Url::parse("https://apis.ilanzou.com/unproved/7n/results").unwrap();
        callback_url
            .query_pairs_mut()
            .append_pair("tokenList", callback)
            .append_pair("tokenTime", &callback_time);
        let endpoint = format!("{}?{}", callback_url.path(), callback_url.query().unwrap());
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(operation) = operation {
                operation.wait_for_transfer()?;
            }
            let response = self.json_request("POST", &endpoint, None, token)?;
            let list = response["list"]
                .as_array()
                .ok_or_else(|| CoreError::parse("官方入库结果缺少任务列表"))?;
            if let Some(item) = list
                .iter()
                .find(|item| item["token"].as_str() == Some(callback))
            {
                match item["status"].as_i64() {
                    Some(1) => {
                        let result = upload_result(item, metadata.len())?;
                        if let Some(operation) = operation {
                            operation.check_cancelled()?;
                            finish_upload_progress(operation, metadata.len(), window);
                        }
                        return Ok(result);
                    }
                    Some(-1) => {
                        return Err(CoreError::remote("文件传输完成，但官方入库失败", true))
                    }
                    _ => {}
                }
            }
            if Instant::now() >= deadline {
                return Err(CoreError::new("timeout", "等待官方确认上传结果超时", true));
            }
            std::thread::sleep(Duration::from_millis(1300));
        }
    }

    fn upload_host(&self, access: &str, bucket: &str) -> CoreResult<String> {
        #[cfg(test)]
        if self.api_origin.starts_with("http://127.0.0.1:") {
            return Ok(self.api_origin.clone());
        }
        let result = qiniu_response(
            self.client
                .get("https://api.qiniu.com/v2/query")
                .query(&[("ak", access), ("bucket", bucket)])
                .send()
                .map_err(CoreError::from_reqwest)?,
        )?;
        let host = result["up"]["acc"]["main"]
            .as_array()
            .and_then(|hosts| hosts.first())
            .and_then(Value::as_str)
            .ok_or_else(|| CoreError::parse("七牛未返回上传区域"))?;
        let url = reqwest::Url::parse(&format!("https://{host}"))
            .map_err(|_| CoreError::parse("上传区域地址无效"))?;
        if url
            .host_str()
            .is_none_or(|host| !(host.ends_with(".qiniup.com") || host.ends_with(".qiniu.com")))
        {
            return Err(CoreError::parse("上传区域不是七牛官方服务"));
        }
        Ok(format!("https://{host}"))
    }
}

fn finish_upload_progress(
    operation: &OperationHandle,
    bytes: u64,
    window: Option<UploadProgressWindow>,
) {
    match window {
        Some(UploadProgressWindow::Sequential {
            base_bytes,
            total_bytes,
        }) => operation.set_transfer_progress(
            base_bytes.saturating_add(bytes),
            total_bytes.max(base_bytes.saturating_add(bytes)),
        ),
        Some(UploadProgressWindow::Shared) => {}
        None => {
            operation.set_transfer_progress(bytes, bytes);
            operation.complete_unit(0);
        }
    }
}

fn upload_scope(token: &str) -> CoreResult<(String, String)> {
    let fields: Vec<&str> = token.split(':').collect();
    if fields.len() != 3 {
        return Err(CoreError::parse("官方上传令牌格式无效"));
    }
    let policy = URL_SAFE_NO_PAD
        .decode(fields[2].trim_end_matches('='))
        .map_err(|_| CoreError::parse("官方上传策略格式无效"))?;
    let policy: Value =
        serde_json::from_slice(&policy).map_err(|_| CoreError::parse("官方上传策略不是JSON"))?;
    let bucket = policy["scope"]
        .as_str()
        .and_then(|scope| scope.split(':').next())
        .filter(|bucket| {
            !bucket.is_empty()
                && bucket
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .ok_or_else(|| CoreError::parse("官方上传策略缺少存储空间"))?;
    Ok((fields[0].to_owned(), bucket.to_owned()))
}

fn qiniu_response(response: Response) -> CoreResult<Value> {
    if !response.status().is_success() {
        return Err(CoreError::remote(
            format!("七牛传输 HTTP {}", response.status().as_u16()),
            response.status().is_server_error(),
        ));
    }
    response
        .json()
        .map_err(|_| CoreError::parse("七牛传输响应不是JSON"))
}

fn upload_result(item: &Value, bytes: u64) -> CoreResult<Value> {
    let id = match &item["fileId"] {
        Value::String(id) if !id.is_empty() => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => return Err(CoreError::parse("官方上传确认缺少文件ID")),
    };
    Ok(json!({"success":true,"id":id,"uploadedBytes":bytes,"item":item}))
}

#[cfg(test)]
mod tests {
    use crate::premium::client::{tests::official_api, PremiumHttpClient};
    use serde_json::Value;

    #[test]
    fn upload_object_keys_do_not_collide_for_concurrent_parts_at_the_same_timestamp() {
        let now = time::OffsetDateTime::from_unix_timestamp(1_790_000_000).unwrap();
        let first = super::upload_object_key("synthetic-account", now);
        let second = super::upload_object_key("synthetic-account", now);
        assert_ne!(first, second);
        assert!(first.starts_with("disk/"));
        assert!(first.contains("/synthetic-account/"));
        assert!(first.ends_with(".rar"));
    }

    #[test]
    fn upload_uses_token_parts_and_official_result_confirmation() {
        let (base, worker) = official_api(vec![
            r#"{"code":200,"upToken":"access:signature:eyJzY29wZSI6ImJ1Y2tldCJ9"}"#,
            r#"{"uploadId":"server-upload"}"#,
            r#"{"etag":"server-part"}"#,
            r#"{"token":"server-callback"}"#,
            r#"{"code":200,"list":[{"token":"server-callback","status":1,"fileId":79,"fileName":"asset.txt"}]}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("asset.txt");
        std::fs::write(&file, b"real bytes").unwrap();
        let result = client
            .upload_local(
                "synthetic-token",
                "synthetic-account",
                "42",
                file.to_str().unwrap(),
            )
            .unwrap();
        assert_eq!(result["id"], "79");
        assert_eq!(result["uploadedBytes"], 10);
        let requests = worker.join().unwrap();
        assert!(requests[0].starts_with("POST /proved/7n/getUpToken?"));
        let body: Value =
            serde_json::from_str(requests[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["folderId"], "42");
        assert_eq!(body["fileSize"], 1);
        assert!(body.get("md5").is_none());
        assert!(requests[1].starts_with("POST /buckets/bucket/objects/"));
        assert!(requests[2].starts_with("PUT /buckets/bucket/objects/"));
        assert_eq!(requests[2].split("\r\n\r\n").nth(1), Some("real bytes"));
        assert!(!requests[2].to_ascii_lowercase().contains("content-md5"));
        assert!(requests[3].contains("\"etag\":\"server-part\""));
        assert!(requests[4].starts_with("POST /unproved/7n/results?"));
        assert!(requests[4].contains("tokenList=server-callback"));
        let path = requests[4]
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        let url = reqwest::Url::parse(&format!("http://127.0.0.1{path}")).unwrap();
        let time = url
            .query_pairs()
            .find(|(key, _)| key == "tokenTime")
            .unwrap()
            .1;
        let format = regex::Regex::new(
            r"^(Mon|Tue|Wed|Thu|Fri|Sat|Sun) (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{2} \d{4} \d{2}:\d{2}:\d{2} GMT[+-]\d{4} \([A-Za-z0-9+-]+\)$"
        ).unwrap();
        assert!(
            format.is_match(&time),
            "unexpected tokenTime format: {time}"
        );
        assert!(requests
            .iter()
            .all(|request| !request.contains("/proved/file/upload/link")));
    }

    #[test]
    fn upload_token_size_is_integer_kib_rounded_up_at_boundaries() {
        let response = r#"{"code":200,"upToken":"-1","map":{"fileId":79}}"#;
        let (base, worker) = official_api(vec![response, response, response]);
        let client = PremiumHttpClient::for_test(base);
        let directory = tempfile::tempdir().unwrap();
        for length in [1usize, 1024, 1025] {
            let file = directory.path().join(format!("size-{length}.bin"));
            std::fs::write(&file, vec![b'x'; length]).unwrap();
            client
                .upload_local(
                    "synthetic-token",
                    "synthetic-account",
                    "42",
                    file.to_str().unwrap(),
                )
                .unwrap();
        }
        let requests = worker.join().unwrap();
        for (request, expected) in requests.iter().zip([1, 1, 2]) {
            assert!(request.starts_with("POST /proved/7n/getUpToken?"));
            let body: Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body["fileSize"], expected);
        }
    }

    #[test]
    fn upload_confirmation_uses_post_and_console_time_format() {
        let (base, worker) = official_api(vec![
            r#"{"code":200,"upToken":"access:signature:eyJzY29wZSI6ImJ1Y2tldCJ9"}"#,
            r#"{"uploadId":"server-upload"}"#,
            r#"{"etag":"server-part"}"#,
            r#"{"token":"server-callback"}"#,
            r#"{"code":200,"list":[{"token":"server-callback","status":1,"fileId":79}]}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"x").unwrap();
        client
            .upload_local(
                "synthetic-token",
                "synthetic-account",
                "42",
                file.path().to_str().unwrap(),
            )
            .unwrap();
        let requests = worker.join().unwrap();
        let line = requests[4].lines().next().unwrap();
        let path = line.split_whitespace().nth(1).unwrap();
        let url = reqwest::Url::parse(&format!("http://127.0.0.1{path}")).unwrap();
        let time = url
            .query_pairs()
            .find(|(key, _)| key == "tokenTime")
            .unwrap()
            .1;
        let format = regex::Regex::new(
            r"^(Mon|Tue|Wed|Thu|Fri|Sat|Sun) (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{2} \d{4} \d{2}:\d{2}:\d{2} GMT[+-]\d{4} \([A-Za-z0-9+-]+\)$"
        ).unwrap();
        assert_eq!(
            (
                line.starts_with("POST /unproved/7n/results?"),
                format.is_match(&time)
            ),
            (true, true),
            "unexpected confirmation method or tokenTime: {time}"
        );
    }

    #[test]
    fn completed_transfer_is_not_success_when_official_import_fails() {
        let (base, worker) = official_api(vec![
            r#"{"code":200,"upToken":"access:signature:eyJzY29wZSI6ImJ1Y2tldCJ9"}"#,
            r#"{"uploadId":"server-upload"}"#,
            r#"{"etag":"server-part"}"#,
            r#"{"token":"server-callback"}"#,
            r#"{"code":200,"list":[{"token":"server-callback","status":-1}]}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"failed import").unwrap();
        assert!(client
            .upload_local(
                "synthetic-token",
                "synthetic-account",
                "42",
                file.path().to_str().unwrap()
            )
            .is_err());
        worker.join().unwrap();
    }
}
#[test]
fn cancelled_premium_transfer_does_not_open_the_source_or_create_an_upload() {
    let operation = crate::operation::begin(
        Some("premium-upload-cancelled"),
        crate::operation::OperationKind::Upload,
    )
    .unwrap()
    .unwrap();
    operation.request_cancel();
    let client = PremiumHttpClient::for_test("http://127.0.0.1:9".into());
    let error = client
        .upload_local_with_operation(
            "synthetic-token",
            "synthetic",
            "0",
            "not-opened",
            Some(&operation),
        )
        .unwrap_err();
    assert_eq!(error.code, "cancelled");
    operation.finish_cancelled();
    crate::operation::forget("premium-upload-cancelled").unwrap();
}
