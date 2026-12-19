use super::PremiumClient;
use crate::{
    compat,
    error::{CoreError, CoreResult},
    model::CloudItem,
    operation::OperationHandle,
    session::SessionClient,
    validation,
};
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
};

impl PremiumClient {
    pub fn copy_item(
        &self,
        id: &str,
        is_folder: bool,
        target_id: &str,
        temp_dir: &str,
    ) -> CoreResult<Value> {
        self.require_session()?;
        validation::id(target_id, "targetId")?;
        let source = self.metadata(id, is_folder)?;
        let mut plan = Vec::new();
        let mut pending = VecDeque::new();
        if is_folder {
            if id == target_id {
                return Err(CoreError::invalid("不能复制到源目录内"));
            }
            pending.push_back(id.to_owned());
        }
        while let Some(parent) = pending.pop_front() {
            for item in self.folder_items(&parent)? {
                if item.is_folder {
                    if item.id == target_id {
                        return Err(CoreError::invalid("不能复制到源目录的子目录内"));
                    }
                    pending.push_back(item.id.clone());
                }
                plan.push((parent.clone(), item));
            }
        }
        let mut destinations = std::collections::HashMap::new();
        let mut folders = 0;
        let mut files = 0;
        let created_id = if is_folder {
            let created = self.mkdir(
                target_id,
                &source.name,
                source.description.as_deref().unwrap_or_default(),
            )?;
            let created_id = created["id"].as_str().unwrap().to_owned();
            destinations.insert(id.to_owned(), created_id.clone());
            folders += 1;
            created_id
        } else {
            files += 1;
            self.copy_file(&source, target_id, Path::new(temp_dir))?
        };
        for (parent, item) in plan {
            let target = &destinations[&parent];
            if item.is_folder {
                let created = self.mkdir(
                    target,
                    &item.name,
                    item.description.as_deref().unwrap_or_default(),
                )?;
                destinations.insert(item.id, created["id"].as_str().unwrap().to_owned());
                folders += 1;
            } else {
                self.copy_file(&item, target, Path::new(temp_dir))?;
                files += 1;
            }
        }
        Ok(
            json!({"id":created_id,"createdId":created_id,"sourceId":id,"targetId":target_id,"copiedFiles":files,"copiedFolders":folders}),
        )
    }

    fn copy_file(&self, item: &CloudItem, target_id: &str, temp_root: &Path) -> CoreResult<String> {
        validation::safe_filename(&item.name)?;
        fs::create_dir_all(temp_root)?;
        let directory = crate::transfer::create_copy_temp_dir(temp_root, &item.id)?;
        let result = (|| {
            let path = directory.join(&item.name);
            let downloaded =
                self.download_to(&item.id, Some(&item.name), path.to_str().unwrap(), None)?;
            let uploaded = self.upload(target_id, downloaded["path"].as_str().unwrap())?;
            let id = uploaded["id"]
                .as_str()
                .ok_or_else(|| CoreError::parse("复制上传未返回文件 ID"))?;
            self.http.rename(
                self.require_session()?,
                id,
                false,
                &item.name,
                item.description.as_deref().unwrap_or_default(),
            )?;
            Ok(id.to_owned())
        })();
        fs::remove_dir_all(directory)?;
        result
    }

    pub(super) fn folder_items(&self, folder_id: &str) -> CoreResult<Vec<CloudItem>> {
        let mut page = 1;
        let mut output = Vec::new();
        loop {
            let (items, _, more) =
                self.http
                    .list_files(self.require_session()?, folder_id, page, 100)?;
            output.extend(items);
            if !more {
                return Ok(output);
            }
            page += 1;
        }
    }

    pub fn metadata(&self, id: &str, is_folder: bool) -> CoreResult<CloudItem> {
        self.require_session()?;
        validation::id(id, "id")?;
        let mut pending = VecDeque::from(["0".to_owned()]);
        let mut visited = HashSet::new();
        while let Some(folder) = pending.pop_front() {
            if !visited.insert(folder.clone()) {
                continue;
            }
            let items = self.folder_items(&folder)?;
            for item in items {
                if item.id == id && item.is_folder == is_folder {
                    return Ok(item);
                }
                if item.is_folder {
                    pending.push_back(item.id);
                }
            }
        }
        Err(CoreError::new("not_found", "优享文件或文件夹不存在", false))
    }

    pub fn get_description(&self, id: &str, is_folder: bool) -> CoreResult<Value> {
        let item = self.metadata(id, is_folder)?;
        Ok(
            json!({"id":id,"isFolder":is_folder,"name":item.name,"description":item.description.unwrap_or_default()}),
        )
    }

    pub(crate) fn download_to(
        &self,
        id: &str,
        name: Option<&str>,
        destination: &str,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<Value> {
        self.require_session()?;
        if let Some(operation) = operation {
            operation.check_cancelled()?;
            operation.set_total_units(1);
        }
        let requested = PathBuf::from(destination);
        let directory_target = requested.is_dir()
            || destination.ends_with('/')
            || destination.ends_with(std::path::MAIN_SEPARATOR);
        let path = if directory_target {
            let item = self.metadata(id, false)?;
            let name = name.unwrap_or(&item.name);
            validation::safe_filename(name)?;
            requested.join(name)
        } else {
            requested
        };
        let url = self
            .http
            .download_redirect(self.require_session()?, &self.user_id, id)?;
        download_from_url(&url, &path, directory_target, operation)
    }
}

fn download_from_url(
    url: &str,
    path: &Path,
    directory_target: bool,
    operation: Option<&OperationHandle>,
) -> CoreResult<Value> {
    SessionClient::validate_destination(path)?;
    if path.exists() {
        return Err(CoreError::new("already_exists", "目标文件已存在", false));
    }
    let pending = crate::transfer::part_path(path);
    let result = (|| {
        let bytes = crate::http_client::HttpClient::new()?
            .download_with_operation(url, "", &pending, operation)?;
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let unpacked = compat::unwrap_in_place(&pending)?;
        let final_path = crate::transfer::finalize_download(
            &pending,
            path,
            directory_target.then(|| path.parent().unwrap()),
            &unpacked,
        )?;
        if let Some(operation) = operation {
            operation.complete_unit(0);
        }
        Ok(
            json!({"path":final_path.to_string_lossy(),"bytesDownloaded":bytes,"bytesWritten":unpacked.bytes,"compatUnwrapped":unpacked.unwrapped,"directUrlResolved":true}),
        )
    })();
    if result.is_err() && pending.exists() {
        fs::remove_file(pending)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::premium::client::{tests::official_api, PremiumHttpClient};
    use std::collections::HashMap;

    #[test]
    fn file_copy_downloads_and_uploads_the_bytes_and_keeps_the_description() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let payload_url = format!("{base}/payload");
        let worker = std::thread::spawn(move || {
            let responses = vec![
                ("200 OK","".to_owned(),r#"{"code":200,"list":[{"fileType":1,"fileId":5,"fileName":"asset.txt","fileDesc":"original description"}],"totalPage":1}"#.to_owned()),
                ("302 Found",format!("Location: {payload_url}\r\n"),String::new()),
                ("200 OK","".into(),"copied text bytes".into()),
                ("200 OK","".into(),r#"{"code":200,"upToken":"access:signature:eyJzY29wZSI6ImJ1Y2tldCJ9"}"#.into()),
                ("200 OK","".into(),r#"{"uploadId":"server-upload"}"#.into()),
                ("200 OK","".into(),r#"{"etag":"server-part"}"#.into()),
                ("200 OK","".into(),r#"{"token":"server-callback"}"#.into()),
                ("200 OK","".into(),r#"{"code":200,"list":[{"token":"server-callback","status":1,"fileId":79,"fileName":"asset.txt"}]}"#.into()),
                ("200 OK","".into(),r#"{"code":200}"#.into()),
            ];
            responses.into_iter().map(|(status,headers,body)|{
                let (mut stream,_) = listener.accept().unwrap();
                stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
                let mut bytes=Vec::new();
                let mut buffer=[0;4096];
                loop {
                    let read=stream.read(&mut buffer).unwrap();
                    assert!(read>0);
                    bytes.extend_from_slice(&buffer[..read]);
                    if let Some(end)=bytes.windows(4).position(|part|part==b"\r\n\r\n"){
                        let headers=String::from_utf8_lossy(&bytes[..end]);
                        let length:usize=headers.lines().find_map(|line|{
                            let (name,value)=line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length").then(||value.trim().parse().unwrap())
                        }).unwrap_or(0);
                        if bytes.len()>=end+4+length {break;}
                    }
                }
                write!(stream,"HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                String::from_utf8(bytes).unwrap()
            }).collect::<Vec<_>>()
        });
        let client = PremiumClient {
            http: PremiumHttpClient::for_test(base),
            token: "synthetic-token".into(),
            user_id: "42".into(),
            account: "synthetic".into(),
            is_vip: false,
            items: HashMap::new(),
            shares: HashMap::new(),
        };
        let directory = tempfile::tempdir().unwrap();
        let copied = client
            .copy_item("5", false, "10", directory.path().to_str().unwrap())
            .unwrap();
        assert_eq!(copied["id"], "79");
        assert_eq!(copied["copiedFiles"], 1);
        let requests = worker.join().unwrap();
        assert!(requests[1].starts_with("GET /unproved/file/redirect?"));
        assert!(requests[5].starts_with("PUT /buckets/bucket/objects/"));
        assert_eq!(
            requests[5].split("\r\n\r\n").nth(1),
            Some("copied text bytes")
        );
        let edit: Value =
            serde_json::from_str(requests[8].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            edit,
            json!({"fileId":"79","fileName":"asset.txt","fileDesc":"original description"})
        );
        assert!(directory.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn folder_copy_creates_the_remote_tree_and_retains_descriptions() {
        let (base, worker) = official_api(vec![
            r#"{"code":200,"list":[{"fileType":2,"folderId":5,"folderName":"original","folderDesc":"root description"}],"totalPage":1}"#,
            r#"{"code":200,"list":[{"fileType":2,"folderId":7,"folderName":"child","folderDesc":"child description"}],"totalPage":1}"#,
            r#"{"code":200,"list":[],"totalPage":1}"#,
            r#"{"code":200,"list":[],"totalPage":1}"#,
            r#"{"code":200,"folderId":100}"#,
            r#"{"code":200,"list":[],"totalPage":1}"#,
            r#"{"code":200,"folderId":200}"#,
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
        let directory = tempfile::tempdir().unwrap();
        let result = client
            .copy_item("5", true, "10", directory.path().to_str().unwrap())
            .unwrap();
        assert_eq!(result["id"], "100");
        assert_eq!(result["copiedFolders"], 2);
        let requests = worker.join().unwrap();
        let body = |index: usize| {
            serde_json::from_str::<Value>(requests[index].split("\r\n\r\n").nth(1).unwrap())
                .unwrap()
        };
        assert_eq!(
            body(4),
            json!({"folderId":"10","folderName":"original","folderDesc":"root description"})
        );
        assert_eq!(
            body(6),
            json!({"folderId":"100","folderName":"child","folderDesc":"child description"})
        );
        assert!(requests
            .iter()
            .all(|request| !request.contains("/proved/file/move")));
    }

    #[test]
    fn copying_a_folder_into_its_child_fails_before_remote_mutation() {
        let (base, worker) = official_api(vec![
            r#"{"code":200,"list":[{"fileType":2,"folderId":5,"folderName":"original"}],"totalPage":1}"#,
            r#"{"code":200,"list":[{"fileType":2,"folderId":7,"folderName":"child"}],"totalPage":1}"#,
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
        assert_eq!(
            client.copy_item("5", true, "7", "unused").unwrap_err().code,
            "invalid_argument"
        );
        assert!(worker
            .join()
            .unwrap()
            .iter()
            .all(|request| request.starts_with("GET ")));
    }
}
