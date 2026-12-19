use super::PremiumClient;
use crate::{
    error::{CoreError, CoreResult},
    fragment_management::FragmentBackend,
    http_client::UploadProgressWindow,
    operation::OperationHandle,
};
use serde_json::Value;
use std::path::Path;

impl FragmentBackend for PremiumClient {
    fn fragment_identity(&self) -> CoreResult<(&str, &str)> {
        self.require_session()?;
        Ok(("premium", &self.user_id))
    }

    fn fragment_capabilities(&self) -> CoreResult<Value> {
        self.account_capabilities()
    }

    fn fragment_mkdir(&self, parent: &str, name: &str) -> CoreResult<String> {
        let value = self.mkdir(parent, name, "")?;
        value["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| CoreError::parse("优享分片目录缺少 ID"))
    }

    fn fragment_upload_file(
        &self,
        folder: &str,
        path: &str,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<Value> {
        let mut result = self.upload_with_progress_window(
            folder,
            Path::new(path),
            operation,
            Some(UploadProgressWindow::Shared),
        )?;
        result["uploadedName"] = result["item"]["fileName"].clone();
        Ok(result)
    }

    fn fragment_share_url(&self, id: &str) -> CoreResult<String> {
        let token = self.require_session()?;
        let previous = self.http.existing_share(token, id, false)?;
        let value = self
            .http
            .share_with_previous(token, id, false, None, previous.as_ref())?;
        crate::cloud_driver::with_resource_url(value)?["resourceUrl"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| CoreError::parse("优享分片缺少永久分享链接"))
    }

    fn fragment_children(&self, id: &str) -> CoreResult<Vec<crate::model::CloudItem>> {
        self.folder_items(id)
    }

    fn fragment_set_description(&self, id: &str, name: &str, description: &str) -> CoreResult<()> {
        self.http
            .rename(self.require_session()?, id, true, name, description)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cloud_driver::execute_premium,
        fragment::{FragmentMode, FragmentSplitPolicy},
        model::Command,
        premium::client::PremiumHttpClient,
    };
    use serde_json::json;
    use std::{
        collections::HashMap,
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
        time::Duration,
    };

    #[test]
    fn premium_fragment_folder_share_reconstructs_links_after_restarting_the_client() {
        let manifest = crate::fragment::FragmentManifest::new(
            FragmentMode::ByteSplit,
            "payload.bin".into(),
            20,
            2,
            false,
        )
        .unwrap();
        let empty = json!({"code":200,"list":[],"totalPage":1});
        let folder = json!({"code":200,"list":[{"fileType":2,"folderId":10,"folderName":"payload.bin","folderDesc":manifest.description_marker().unwrap()}],"totalPage":1});
        let children = json!({"code":200,"list":[{"fileType":2,"folderId":11,"folderName":"1"},{"fileType":2,"folderId":12,"folderName":"2"}],"totalPage":1});
        let file = |id, index| json!({"code":200,"list":[{"fileType":1,"fileId":id,"fileName":manifest.upload_file_name(index).unwrap()}],"totalPage":1});
        let share =
            |suffix| json!({"code":200,"shareUrl":format!("https://www.ilanzou.com/s/{suffix}")});
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            empty.to_string(),
            share("root").to_string(),
            folder.to_string(),
            children.to_string(),
            file(21, 1).to_string(),
            empty.to_string(),
            share("part1").to_string(),
            file(22, 2).to_string(),
            empty.to_string(),
            share("part2").to_string(),
        ]);
        let mut client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "synthetic-token".into(),
            user_id: "42".into(),
            account: "synthetic".into(),
            is_vip: false,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        let value = client.share_info("10", true).unwrap();
        assert_eq!(value["fragmented"], true);
        assert_eq!(value["description"], "");
        let links =
            crate::fragment::parse_part_links(value["fragmentExternalLinks"].as_str().unwrap())
                .unwrap();
        assert_eq!(links.manifest, manifest);
        assert_eq!(links.parts[0].share_url, "https://www.ilanzou.com/s/part1");
        assert_eq!(links.parts[1].share_url, "https://www.ilanzou.com/s/part2");
        worker.join().unwrap();
    }

    #[test]
    fn premium_fragment_driver_sends_real_parts_and_commits_after_official_confirmation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (done, finished) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let mut requests = Vec::new();
            let mut names = HashMap::new();
            let mut sequence = 0;
            loop {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if finished.try_recv() != Err(mpsc::TryRecvError::Empty) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let length: usize = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8(bytes).unwrap();
                let endpoint = request.split_whitespace().nth(1).unwrap();
                let url = reqwest::Url::parse(&format!("http://example.test{endpoint}")).unwrap();
                let body = request.split_once("\r\n\r\n").unwrap().1;
                let response = match url.path() {
                    "/proved/user/account/map" => json!({"code":200,"map":{"userId":42,"account":"synthetic"}}),
                    "/proved/user/info/map" => json!({"code":200,"map":{"isVip":0}}),
                    "/proved/record/file/list" | "/proved/record/share/list" => json!({"code":200,"list":[],"total":0,"totalPage":1}),
                    "/proved/file/folder/save" => {
                        sequence += 1;
                        json!({"code":200,"data":{"folderId":sequence}})
                    }
                    "/proved/7n/getUpToken" => {
                        let value: Value = serde_json::from_str(body).unwrap();
                        names.insert(value["fileName"].as_str().unwrap().to_owned(), value["folderId"].as_str().unwrap().to_owned());
                        json!({"code":200,"upToken":"access:signature:eyJzY29wZSI6ImJ1Y2tldCJ9"})
                    }
                    path if path.starts_with("/buckets/") && path.ends_with("/uploads") => {
                        sequence += 1;
                        json!({"uploadId":format!("upload-{sequence}")})
                    }
                    path if path.starts_with("/buckets/") && request.starts_with("PUT ") => json!({"etag":"official-part"}),
                    path if path.starts_with("/buckets/") => {
                        let value: Value = serde_json::from_str(body).unwrap();
                        json!({"token":value["fname"]})
                    }
                    "/unproved/7n/results" => {
                        let name = url.query_pairs().find(|(key,_)|key == "tokenList").unwrap().1.into_owned();
                        json!({"code":200,"list":[{"token":name,"status":1,"fileId":format!("f{}",names[&name]),"fileName":name}]})
                    }
                    "/proved/share/url" => {
                        let value: Value = serde_json::from_str(body).unwrap();
                        json!({"code":200,"shareUrl":format!("https://www.ilanzou.com/s/{}",value["fileIds"].as_str().unwrap())})
                    }
                    "/proved/file/folder/edit" => json!({"code":200}),
                    path => panic!("unexpected request {path}"),
                }.to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).unwrap();
                requests.push(request);
            }
            requests
        });
        let mut client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "synthetic-token".into(),
            user_id: "42".into(),
            account: "synthetic".into(),
            is_vip: false,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("actual.bin");
        std::fs::write(&source, b"real first and second fragment bytes").unwrap();
        let unknown = execute_premium(
            &mut client,
            Command::FragmentUploadPlan {
                path: source.to_string_lossy().into_owned(),
                mode: FragmentMode::ByteSplit,
                split: FragmentSplitPolicy::Automatic,
            },
            None,
        )
        .unwrap_err();
        assert_eq!(unknown.code, "upload_limit_unknown");
        let operation = crate::operation::begin(
            Some("premium-fragment-http"),
            crate::operation::OperationKind::Upload,
        )
        .unwrap()
        .unwrap();
        let value = execute_premium(
            &mut client,
            Command::UploadFragmented {
                folder_id: "-1".into(),
                path: source.to_string_lossy().into_owned(),
                checkpoint_directory: directory.path().to_string_lossy().into_owned(),
                mode: FragmentMode::ByteSplit,
                split: FragmentSplitPolicy::Parts { part_count: 2 },
                operation_id: None,
            },
            Some(&operation),
        )
        .unwrap();
        done.send(()).unwrap();
        let requests = worker.join().unwrap();
        assert_eq!(value["state"], "completed");
        for part in value["parts"].as_array().unwrap() {
            assert!(part["uploadedName"].as_str().unwrap().ends_with(".apk"));
            assert!(part["shareUrl"]
                .as_str()
                .unwrap()
                .starts_with("https://www.ilanzou.com/s/"));
        }
        let mut uploaded = requests
            .iter()
            .filter(|request| request.starts_with("PUT "))
            .map(|request| request.split_once("\r\n\r\n").unwrap().1.to_owned())
            .collect::<Vec<_>>();
        uploaded.sort();
        let prepared =
            crate::fragment::PreparedFragments::prepare(&source, FragmentMode::ByteSplit, 2)
                .unwrap();
        let mut expected = prepared
            .pieces
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(uploaded, expected);
        assert!(requests
            .last()
            .unwrap()
            .starts_with("POST /proved/file/folder/edit?"));
        let commit: Value =
            serde_json::from_str(requests.last().unwrap().split_once("\r\n\r\n").unwrap().1)
                .unwrap();
        assert!(crate::fragment::FragmentManifest::parse_description(
            commit["folderDesc"].as_str().unwrap()
        )
        .unwrap()
        .is_some());
        let progress = crate::operation::status(operation.operation_id()).unwrap();
        assert_eq!(progress["completedUnits"], 2);
        assert_eq!(progress["totalUnits"], 2);
        assert_eq!(
            progress["bytesTransferred"],
            std::fs::metadata(&source).unwrap().len()
        );
    }
}
