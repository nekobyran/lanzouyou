use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    error::{CoreError, CoreResult},
    fragment::{
        confirmed_single_file_limit, plan_fragment_upload, FragmentManifest, FragmentMode,
        FragmentSplitPolicy, FragmentUploadPlan, PreparedFragments,
    },
    operation::OperationHandle,
    session::SessionClient,
    validation,
};

#[derive(Clone, Debug)]
struct FragmentUploadWork {
    index: usize,
    folder_id: String,
    path: PathBuf,
    bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadedFragment {
    index: usize,
    binary_index: String,
    folder_id: String,
    file_id: String,
    uploaded_name: String,
    share_url: String,
    part_url: String,
    bytes: u64,
}

static CHECKPOINT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
struct FragmentCheckpointState {
    user_id: String,
    target_id: String,
    source: PathBuf,
    source_bytes: u64,
    source_modified: u128,
    manifest: FragmentManifest,
    root_id: Option<String>,
    folders: BTreeMap<usize, String>,
    files: BTreeMap<usize, (String, String)>,
    uploaded: Vec<UploadedFragment>,
}

struct FragmentCheckpoint {
    path: PathBuf,
    state: FragmentCheckpointState,
}

impl FragmentCheckpoint {
    fn load_or_create(
        root: &Path,
        user_id: &str,
        target_id: &str,
        source: &Path,
        manifest: &FragmentManifest,
    ) -> CoreResult<Self> {
        let directory = root.join("fragment-uploads");
        fs::create_dir_all(&directory)?;
        let source = source.canonicalize()?;
        let metadata = fs::metadata(&source)?;
        let source_modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_err(|_| CoreError::invalid("源文件修改时间无效"))?
            .as_nanos();
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let state: FragmentCheckpointState = serde_json::from_slice(&fs::read(&path)?)
                .map_err(|_| CoreError::parse("分片续传记录格式无效"))?;
            if state.user_id == user_id
                && state.target_id == target_id
                && state.source == source
                && state.source_bytes == metadata.len()
                && state.source_modified == source_modified
                && state.manifest == *manifest
            {
                return Ok(Self { path, state });
            }
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = CHECKPOINT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let checkpoint = Self {
            path: directory.join(format!("upload-{stamp}-{sequence}.json")),
            state: FragmentCheckpointState {
                user_id: user_id.to_owned(),
                target_id: target_id.to_owned(),
                source,
                source_bytes: metadata.len(),
                source_modified,
                manifest: manifest.clone(),
                root_id: None,
                folders: BTreeMap::new(),
                files: BTreeMap::new(),
                uploaded: Vec::new(),
            },
        };
        checkpoint.save()?;
        Ok(checkpoint)
    }

    fn save(&self) -> CoreResult<()> {
        let bytes = serde_json::to_vec(&self.state)
            .map_err(|_| CoreError::parse("分片续传记录序列化失败"))?;
        let pending = self.path.with_extension("writing");
        fs::write(&pending, bytes)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&pending)?
            .sync_all()?;
        fs::rename(pending, &self.path)?;
        Ok(())
    }

    fn part_completed(&self, index: usize) -> bool {
        self.state.uploaded.iter().any(|part| part.index == index)
    }
}

pub(crate) trait FragmentBackend: Sync {
    fn fragment_identity(&self) -> CoreResult<(&str, &str)>;
    fn fragment_capabilities(&self) -> CoreResult<Value>;
    fn fragment_mkdir(&self, parent: &str, name: &str) -> CoreResult<String>;
    fn fragment_upload_file(
        &self,
        folder: &str,
        path: &str,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<Value>;
    fn fragment_share_url(&self, id: &str) -> CoreResult<String>;
    fn fragment_children(&self, id: &str) -> CoreResult<Vec<crate::model::CloudItem>>;
    fn fragment_set_description(&self, id: &str, name: &str, description: &str) -> CoreResult<()>;
}

impl FragmentBackend for SessionClient {
    fn fragment_identity(&self) -> CoreResult<(&str, &str)> {
        self.require_session()?;
        Ok(("ordinary", &self.uid))
    }
    fn fragment_capabilities(&self) -> CoreResult<Value> {
        self.account_capabilities()
    }
    fn fragment_mkdir(&self, parent: &str, name: &str) -> CoreResult<String> {
        self.mkdir_id(parent, name, "")
    }
    fn fragment_upload_file(
        &self,
        folder: &str,
        path: &str,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<Value> {
        self.upload_fragment_file(folder, path, operation)
    }
    fn fragment_share_url(&self, id: &str) -> CoreResult<String> {
        Ok(self.share_record(id, false)?.url)
    }
    fn fragment_children(&self, id: &str) -> CoreResult<Vec<crate::model::CloudItem>> {
        self.list_all(id)
    }
    fn fragment_set_description(&self, id: &str, name: &str, description: &str) -> CoreResult<()> {
        self.task(crate::session::map(&[
            ("task", "4"),
            ("folder_id", id),
            ("folder_name", name),
            ("folder_description", description),
        ]))?;
        Ok(())
    }
}

pub(crate) fn fragment_upload_plan<B: FragmentBackend>(
    backend: &B,
    path: &str,
    mode: FragmentMode,
    split: &FragmentSplitPolicy,
) -> CoreResult<FragmentUploadPlan> {
    backend.fragment_identity()?;
    let account_limit = match backend.fragment_capabilities() {
        Ok(capabilities) => confirmed_single_file_limit(&capabilities).ok(),
        Err(error)
            if matches!(split, FragmentSplitPolicy::Automatic)
                || error.code == "session_expired" =>
        {
            return Err(error);
        }
        Err(_) => None,
    };
    plan_fragment_upload(Path::new(path), mode, split, account_limit.as_ref())
}

pub(crate) fn upload_fragmented<B: FragmentBackend>(
    backend: &B,
    folder_id: &str,
    path: &str,
    mode: FragmentMode,
    split: &FragmentSplitPolicy,
    operation: Option<&OperationHandle>,
    checkpoint_directory: &str,
) -> CoreResult<Value> {
    backend.fragment_identity()?;
    validation::id(folder_id, "folderId")?;
    if let Some(operation) = operation {
        operation.check_cancelled()?;
    }

    let plan = fragment_upload_plan(backend, path, mode, split)?;
    let prepared =
        PreparedFragments::prepare(PathBuf::from(path).as_path(), mode, plan.part_count)?;
    let manifest = prepared.manifest.clone();
    let root_description = manifest.description_marker()?;
    let (provider, user_id) = backend.fragment_identity()?;
    let checkpoint_root = if provider == "ordinary" {
        PathBuf::from(checkpoint_directory)
    } else {
        Path::new(checkpoint_directory).join(provider)
    };
    let mut checkpoint = FragmentCheckpoint::load_or_create(
        &checkpoint_root,
        user_id,
        folder_id,
        Path::new(path),
        &manifest,
    )?;
    let root_id = match &checkpoint.state.root_id {
        Some(id) => id.clone(),
        None => {
            let id = backend
                .fragment_mkdir(folder_id, &manifest.original_name)
                .map_err(|error| fragment_stage("create_root_folder", error, None, 0))?;
            checkpoint.state.root_id = Some(id.clone());
            checkpoint
                .save()
                .map_err(|error| fragment_stage("save_root_checkpoint", error, Some(&id), 0))?;
            id
        }
    };

    let mut work = Vec::with_capacity(manifest.part_count);
    let mut total_bytes = 0u64;
    for (offset, path) in prepared.pieces.iter().enumerate() {
        if let Some(operation) = operation {
            operation.check_cancelled().map_err(|error| {
                fragment_stage("create_part_folder", error, Some(&root_id), work.len())
            })?;
        }
        let index = offset + 1;
        let bytes = fs::metadata(path).map_err(CoreError::io)?.len();
        total_bytes = total_bytes.saturating_add(bytes);
        if checkpoint.part_completed(index) {
            continue;
        }
        let child_id = match checkpoint.state.folders.get(&index) {
            Some(id) => id.clone(),
            None => {
                let id = backend
                    .fragment_mkdir(&root_id, &index.to_string())
                    .map_err(|error| {
                        fragment_stage(
                            "create_part_folder",
                            error,
                            Some(&root_id),
                            checkpoint.state.uploaded.len(),
                        )
                    })?;
                checkpoint.state.folders.insert(index, id.clone());
                checkpoint.save()?;
                id
            }
        };
        work.push(FragmentUploadWork {
            index,
            folder_id: child_id,
            path: path.clone(),
            bytes,
        });
    }

    if let Some(operation) = operation {
        operation.set_total_units(manifest.part_count);
        operation.set_transfer_progress(
            checkpoint
                .state
                .uploaded
                .iter()
                .map(|part| part.bytes)
                .sum(),
            total_bytes,
        );
        for _ in &checkpoint.state.uploaded {
            operation.complete_unit(0);
        }
    }

    let checkpoint = Mutex::new(checkpoint);
    let uploaded =
        upload_fragment_work(backend, &manifest, work, operation, &root_id, &checkpoint)?;
    if let Some(operation) = operation {
        operation.wait_for_transfer()?;
    }
    backend.fragment_set_description(&root_id, &manifest.original_name, &root_description)?;
    if let Some(operation) = operation {
        if let Err(error) = operation.check_cancelled() {
            backend.fragment_set_description(&root_id, &manifest.original_name, "")?;
            return Err(error);
        }
    }
    fs::remove_file(&checkpoint.lock().unwrap().path)?;
    let external_links = uploaded
        .iter()
        .map(|part| part.part_url.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    Ok(json!({
        "state": "completed",
        "plan": plan,
        "rootFolderId": root_id,
        "rootName": manifest.original_name,
        "mode": manifest.mode.as_str(),
        "partCount": manifest.part_count,
        "binaryWidth": manifest.binary_width,
        "originalBytes": manifest.original_bytes,
        "archiveInput": manifest.archive_input,
        "parts": uploaded,
        "fragmentExternalLinks": external_links,
    }))
}

fn upload_fragment_work<B: FragmentBackend>(
    backend: &B,
    manifest: &FragmentManifest,
    work: Vec<FragmentUploadWork>,
    operation: Option<&OperationHandle>,
    root_id: &str,
    checkpoint: &Mutex<FragmentCheckpoint>,
) -> CoreResult<Vec<UploadedFragment>> {
    let workers = crate::parallelism::transfer_worker_capacity()
        .min(work.len())
        .max(1);
    let queue = Mutex::new(VecDeque::from(work));
    let output = Mutex::new(checkpoint.lock().unwrap().state.uploaded.clone());
    let first_error = Mutex::new(None::<CoreError>);
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if let Some(operation) = operation {
                    if let Err(error) = operation.check_cancelled() {
                        record_first_error(&first_error, error);
                        stop.store(true, Ordering::Release);
                        break;
                    }
                    loop {
                        match operation.admits_new_work() {
                            Ok(true) => break,
                            Ok(false) => thread::sleep(Duration::from_millis(100)),
                            Err(error) => {
                                record_first_error(&first_error, error);
                                stop.store(true, Ordering::Release);
                                return;
                            }
                        }
                    }
                }
                let work = {
                    let mut queue = match queue.lock() {
                        Ok(queue) => queue,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    queue.pop_front()
                };
                let Some(work) = work else {
                    break;
                };
                let path_text = work.path.to_string_lossy().into_owned();
                let existing = checkpoint
                    .lock()
                    .unwrap()
                    .state
                    .files
                    .get(&work.index)
                    .cloned();
                let uploaded = match existing {
                    Some((id, name)) => {
                        if let Some(operation) = operation {
                            operation.add_transferred_bytes(work.bytes as usize);
                        }
                        Ok(json!({"id":id,"uploadedName":name}))
                    }
                    None => backend.fragment_upload_file(&work.folder_id, &path_text, operation),
                };
                let result = uploaded.and_then(|value| {
                    let file_id = value
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| {
                            CoreError::new(
                                "missing_uploaded_file_id",
                                "分片上传完成但缺少文件 ID",
                                false,
                            )
                        })?
                        .to_owned();
                    let uploaded_name = value
                        .get("uploadedName")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    {
                        let mut checkpoint = checkpoint.lock().unwrap();
                        checkpoint
                            .state
                            .files
                            .insert(work.index, (file_id.clone(), uploaded_name.clone()));
                        checkpoint.save()?;
                    }
                    let share = backend.fragment_share_url(&file_id)?;
                    let part_url = manifest.part_uri(work.index, &share)?;
                    Ok(UploadedFragment {
                        index: work.index,
                        binary_index: manifest.binary_index(work.index)?,
                        folder_id: work.folder_id,
                        file_id,
                        uploaded_name,
                        share_url: share,
                        part_url,
                        bytes: work.bytes,
                    })
                });

                match result {
                    Ok(part) => {
                        {
                            let mut checkpoint = checkpoint.lock().unwrap();
                            checkpoint.state.uploaded.push(part.clone());
                            if let Err(error) = checkpoint.save() {
                                record_first_error(&first_error, error);
                                stop.store(true, Ordering::Release);
                                break;
                            }
                        }
                        if let Some(operation) = operation {
                            operation.complete_unit(0);
                        }
                        match output.lock() {
                            Ok(mut output) => output.push(part),
                            Err(poisoned) => poisoned.into_inner().push(part),
                        }
                    }
                    Err(error) => {
                        record_first_error(&first_error, error);
                        stop.store(true, Ordering::Release);
                        break;
                    }
                }
            });
        }
    });

    let error = match first_error.into_inner() {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut output = match output.into_inner() {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    };
    output.sort_by_key(|part| part.index);

    if let Some(error) = error {
        return Err(fragment_stage(
            "upload_part",
            error,
            Some(root_id),
            output.len(),
        ));
    }
    if output.len() != manifest.part_count {
        return Err(
            CoreError::new("fragment_upload_incomplete", "分片上传结果不完整", true).with_details(
                json!({
                    "remoteRootId": root_id,
                    "uploadedParts": output.len(),
                    "expectedParts": manifest.part_count,
                    "partialRemoteRetained": true,
                }),
            ),
        );
    }
    Ok(output)
}

impl SessionClient {
    pub(crate) fn fragment_upload_plan(
        &self,
        path: &str,
        mode: FragmentMode,
        split: &FragmentSplitPolicy,
    ) -> CoreResult<FragmentUploadPlan> {
        fragment_upload_plan(self, path, mode, split)
    }
    pub(crate) fn upload_fragmented(
        &self,
        folder_id: &str,
        path: &str,
        mode: FragmentMode,
        split: &FragmentSplitPolicy,
        operation: Option<&OperationHandle>,
        checkpoint_directory: &str,
    ) -> CoreResult<Value> {
        upload_fragmented(
            self,
            folder_id,
            path,
            mode,
            split,
            operation,
            checkpoint_directory,
        )
    }
    pub(crate) fn fragment_share_info(&self, folder_id: &str) -> CoreResult<Value> {
        self.require_session()?;
        validation::id(folder_id, "folderId")?;
        let metadata = self.managed_metadata(folder_id, true)?;
        let Some(manifest) = FragmentManifest::parse_description(&metadata.description)? else {
            return Ok(json!({"fragmented": false}));
        };

        read_fragment_shares(self, folder_id, &manifest)
    }
}

pub(crate) fn read_fragment_shares<B: FragmentBackend>(
    backend: &B,
    folder_id: &str,
    manifest: &FragmentManifest,
) -> CoreResult<Value> {
    let children = backend.fragment_children(folder_id)?;
    let mut child_ids = BTreeMap::<usize, String>::new();
    for item in children.into_iter().filter(|item| item.is_folder) {
        let Ok(index) = item.name.parse::<usize>() else {
            continue;
        };
        if index > 0 && index <= manifest.part_count && child_ids.insert(index, item.id).is_some() {
            return Err(CoreError::ambiguous("分片目录存在重复数字子目录"));
        }
    }
    if child_ids.len() != manifest.part_count {
        return Err(CoreError::new(
            "fragment_folder_incomplete",
            "分片目录缺少数字子目录",
            false,
        ));
    }

    let mut parts = Vec::<UploadedFragment>::with_capacity(manifest.part_count);
    for index in 1..=manifest.part_count {
        let child_id = child_ids
            .get(&index)
            .ok_or_else(|| CoreError::parse("分片数字子目录不连续"))?;
        let expected_name = manifest.upload_file_name(index)?;
        let files = backend.fragment_children(child_id)?;
        let mut matches = files
            .into_iter()
            .filter(|item| !item.is_folder && item.name == expected_name)
            .collect::<Vec<_>>();
        if matches.len() != 1 {
            return Err(CoreError::ambiguous(format!(
                "分片子目录 {index} 中未找到唯一的 {expected_name}"
            )));
        }
        let file = matches.pop().expect("length checked");
        let share = backend.fragment_share_url(&file.id)?;
        let part_url = manifest.part_uri(index, &share)?;
        parts.push(UploadedFragment {
            index,
            binary_index: manifest.binary_index(index)?,
            folder_id: child_id.clone(),
            file_id: file.id,
            uploaded_name: file.name,
            share_url: share,
            part_url,
            bytes: 0,
        });
    }
    let external_links = parts
        .iter()
        .map(|part| part.part_url.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    Ok(json!({
        "fragmented": true,
        "mode": manifest.mode.as_str(),
        "partCount": manifest.part_count,
        "binaryWidth": manifest.binary_width,
        "originalName": manifest.original_name,
        "originalBytes": manifest.original_bytes,
        "archiveInput": manifest.archive_input,
        "fragmentExternalLinks": external_links,
        "parts": parts,
    }))
}

fn record_first_error(slot: &Mutex<Option<CoreError>>, error: CoreError) {
    let mut slot = match slot.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    if slot.is_none() {
        *slot = Some(error);
    }
}

fn fragment_stage(
    stage: &'static str,
    error: CoreError,
    remote_root_id: Option<&str>,
    uploaded_parts: usize,
) -> CoreError {
    let mut details = json!({
        "stage": stage,
        "uploadedParts": uploaded_parts,
        "partialRemoteRetained": remote_root_id.is_some(),
    });
    if let Some(root) = remote_root_id {
        details["remoteRootId"] = Value::String(root.to_owned());
    }
    CoreError::new(error.code, error.message, error.retriable).with_details(details)
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    struct PremiumFragments {
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        uploads: AtomicU64,
        fail_share: AtomicBool,
        description: Mutex<String>,
    }

    impl FragmentBackend for PremiumFragments {
        fn fragment_identity(&self) -> CoreResult<(&str, &str)> {
            Ok(("premium", "same-user"))
        }
        fn fragment_capabilities(&self) -> CoreResult<Value> {
            Ok(json!({"facts": []}))
        }
        fn fragment_mkdir(&self, parent: &str, name: &str) -> CoreResult<String> {
            Ok(format!("{parent}/{name}"))
        }
        fn fragment_upload_file(
            &self,
            folder: &str,
            path: &str,
            _: Option<&OperationHandle>,
        ) -> CoreResult<Value> {
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            let id = format!("{folder}/{name}");
            self.files
                .lock()
                .unwrap()
                .insert(id.clone(), fs::read(path)?);
            self.uploads.fetch_add(1, Ordering::Relaxed);
            Ok(json!({"id": id, "uploadedName": name}))
        }
        fn fragment_share_url(&self, id: &str) -> CoreResult<String> {
            if self.fail_share.load(Ordering::Relaxed) {
                return Err(CoreError::remote("share interrupted", true));
            }
            Ok(format!(
                "https://www.ilanzou.com/s/{}",
                id.rsplit('/').nth(1).unwrap()
            ))
        }
        fn fragment_children(&self, id: &str) -> CoreResult<Vec<crate::model::CloudItem>> {
            let prefix = format!("{id}/");
            let mut items = BTreeMap::new();
            for path in self.files.lock().unwrap().keys() {
                let Some(rest) = path.strip_prefix(&prefix) else {
                    continue;
                };
                let (name, folder) = match rest.split_once('/') {
                    Some((name, _)) => (name, true),
                    None => (rest, false),
                };
                let mut item = crate::model::CloudItem::folder(format!("{prefix}{name}"), name);
                item.is_folder = folder;
                items.insert(name.to_owned(), item);
            }
            Ok(items.into_values().collect())
        }
        fn fragment_set_description(&self, _: &str, _: &str, description: &str) -> CoreResult<()> {
            *self.description.lock().unwrap() = description.to_owned();
            Ok(())
        }
    }

    #[test]
    fn premium_fragments_resume_accepted_files_and_isolate_ordinary_checkpoints() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("payload.bin");
        fs::write(
            &source,
            b"real bytes reconstructed from both uploaded fragments",
        )
        .unwrap();
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ByteSplit, 2).unwrap();
        let ordinary = FragmentCheckpoint::load_or_create(
            directory.path(),
            "same-user",
            "0",
            &source,
            &prepared.manifest,
        )
        .unwrap();
        let backend = PremiumFragments {
            files: Mutex::new(BTreeMap::new()),
            uploads: AtomicU64::new(0),
            fail_share: AtomicBool::new(true),
            description: Mutex::new(String::new()),
        };
        let split = FragmentSplitPolicy::Parts { part_count: 2 };
        assert!(upload_fragmented(
            &backend,
            "0",
            source.to_str().unwrap(),
            FragmentMode::ByteSplit,
            &split,
            None,
            directory.path().to_str().unwrap()
        )
        .is_err());
        assert!(backend.description.lock().unwrap().is_empty());
        let accepted = backend.files.lock().unwrap().len();
        assert!(accepted > 0);
        backend.fail_share.store(false, Ordering::Relaxed);
        let value = upload_fragmented(
            &backend,
            "0",
            source.to_str().unwrap(),
            FragmentMode::ByteSplit,
            &split,
            None,
            directory.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["state"], "completed");
        assert_eq!(
            backend.uploads.load(Ordering::Relaxed),
            2,
            "accepted fragments were uploaded twice"
        );
        let bytes = backend
            .files
            .lock()
            .unwrap()
            .values()
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(bytes, fs::read(&source).unwrap());
        let links =
            crate::fragment::parse_part_links(value["fragmentExternalLinks"].as_str().unwrap())
                .unwrap();
        assert_eq!(links.parts.len(), 2);
        assert!(links
            .parts
            .iter()
            .all(|part| part.share_url.starts_with("https://www.ilanzou.com/s/")));
        assert!(
            FragmentManifest::parse_description(&backend.description.lock().unwrap())
                .unwrap()
                .is_some()
        );
        assert!(
            ordinary.path.exists(),
            "premium completion removed an ordinary checkpoint"
        );
        assert!(!directory
            .path()
            .join("premium/fragment-uploads")
            .read_dir()
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")));
    }

    #[test]
    fn automatic_plan_uses_the_limit_from_the_account_http_response() {
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            "<table><tr><td>单个文件大小</td><td>10 B</td></tr></table>",
            "<html><body>会员服务</body></html>",
        ]);
        let mut client = SessionClient::for_test(base).unwrap();
        client.cookie = "synthetic-cookie".into();
        client.uid = "synthetic-user".into();
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("large.bin");
        fs::write(&source, vec![7; 25]).unwrap();
        let plan = client
            .fragment_upload_plan(
                source.to_str().unwrap(),
                FragmentMode::ByteSplit,
                &FragmentSplitPolicy::Automatic,
            )
            .unwrap();
        assert_eq!(plan.part_count, 3);
        assert_eq!(plan.part_bytes, 9);
        assert_eq!(plan.account_limit.unwrap().bytes, 10);
        let requests = worker.join().unwrap();
        assert!(requests[0].contains("action=mypower"));
        assert!(requests[1].contains("action=huiyuan"));
    }

    fn restart_http_server(fail_share: bool) -> (String, thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Barrier};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            let uploads = Arc::new(Barrier::new(2));
            let count = if fail_share { 6 } else { 7 };
            let mut handlers = Vec::new();
            for _ in 0..count {
                let (mut stream, _) = listener.accept().unwrap();
                let uploads = uploads.clone();
                handlers.push(thread::spawn(move || {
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
                    let request = String::from_utf8(bytes).unwrap();
                    let body = request.split("\r\n\r\n").nth(1).unwrap();
                    let response = if request.starts_with("GET /mydisk.php") {
                        "<table><tr><td>单个文件大小</td><td>100 MB</td></tr></table>".to_owned()
                    } else if request.starts_with("POST /html5up.php") {
                        assert!(fail_share, "restart reuploaded an accepted fragment");
                        let id = if request.contains("\r\n813\r\n") { "901" } else { "902" };
                        uploads.wait();
                        json!({"zt":1,"text":[{"id":id}]}).to_string()
                    } else {
                        let form: BTreeMap<_, _> = reqwest::Url::parse(&format!("http://example.test/?{body}"))
                            .unwrap().query_pairs().map(|(k,v)|(k.into_owned(),v.into_owned())).collect();
                        match form["task"].as_str() {
                            "22" if fail_share => r#"{"zt":0,"info":"share service interrupted"}"#.into(),
                            "22" => json!({"zt":1,"info":{"f_id":format!("i{}",form["file_id"]),"is_newd":"https://www.lanzoux.com"}}).to_string(),
                            "12" => r#"{"zt":1,"text":"part.bin","info":""}"#.into(),
                            "4" => {
                                assert!(!form["folder_description"].is_empty());
                                r#"{"zt":1}"#.into()
                            }
                            task => panic!("unexpected task: {task}"),
                        }
                    };
                    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).unwrap();
                    request
                }));
            }
            handlers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect()
        });
        (base, worker)
    }

    #[test]
    fn http_restart_confirms_accepted_fragments_without_uploading_them_again() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("real-source.bin");
        fs::write(&source, b"first-partsecond-part").unwrap();
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ByteSplit, 2).unwrap();
        let total: u64 = prepared
            .pieces
            .iter()
            .map(|path| fs::metadata(path).unwrap().len())
            .sum();
        let mut checkpoint = FragmentCheckpoint::load_or_create(
            directory.path(),
            "synthetic-user",
            "-1",
            &source,
            &prepared.manifest,
        )
        .unwrap();
        checkpoint.state.root_id = Some("812".into());
        checkpoint.state.folders = BTreeMap::from([(1, "813".into()), (2, "814".into())]);
        checkpoint.save().unwrap();
        drop(prepared);
        let (base, first_worker) = restart_http_server(true);
        let mut first = SessionClient::for_test(base).unwrap();
        first.cookie = "synthetic-cookie".into();
        first.uid = "synthetic-user".into();
        assert!(first
            .upload_fragmented(
                "-1",
                source.to_str().unwrap(),
                FragmentMode::ByteSplit,
                &FragmentSplitPolicy::Parts { part_count: 2 },
                None,
                directory.path().to_str().unwrap()
            )
            .is_err());
        let first_requests = first_worker.join().unwrap();
        assert_eq!(
            first_requests
                .iter()
                .filter(|request| request.starts_with("POST /html5up.php"))
                .count(),
            2
        );
        drop(first);
        let state: FragmentCheckpointState =
            serde_json::from_slice(&fs::read(&checkpoint.path).unwrap()).unwrap();
        assert_eq!(state.files.len(), 2);
        assert!(state.uploaded.is_empty());
        let (base, second_worker) = restart_http_server(false);
        let mut second = SessionClient::for_test(base).unwrap();
        second.cookie = "synthetic-cookie".into();
        second.uid = "synthetic-user".into();
        let operation = crate::operation::begin(
            Some("fragment-real-http-restart"),
            crate::operation::OperationKind::Upload,
        )
        .unwrap()
        .unwrap();
        let result = second
            .upload_fragmented(
                "-1",
                source.to_str().unwrap(),
                FragmentMode::ByteSplit,
                &FragmentSplitPolicy::Parts { part_count: 2 },
                Some(&operation),
                directory.path().to_str().unwrap(),
            )
            .unwrap();
        let requests = second_worker.join().unwrap();
        assert!(requests
            .iter()
            .all(|request| !request.starts_with("POST /html5up.php")));
        assert_eq!(result["state"], "completed");
        assert!(!checkpoint.path.exists());
        let progress = crate::operation::status(operation.operation_id()).unwrap();
        assert_eq!(progress["completedUnits"], 2);
        assert_eq!(progress["totalBytes"], total);
        assert_eq!(
            progress["bytesTransferred"], total,
            "accepted files lost transfer progress during HTTP restart"
        );
    }

    #[test]
    fn interrupted_http_upload_does_not_advertise_a_complete_fragment_root() {
        let (base, worker) = crate::premium::client::tests::official_api(vec![
            "<table><tr><td>单个文件大小</td><td>100 MB</td></tr></table>",
            "<table><tr><td>单个文件大小</td><td>100 MB</td></tr></table>",
            r#"{"zt":1,"folder":[],"text":[]}"#,
            r#"{"zt":1,"text":[],"info":0}"#,
            r#"{"zt":1,"text":"812"}"#,
            r#"{"zt":1,"folder":[],"text":[]}"#,
            r#"{"zt":1,"text":[],"info":0}"#,
            r#"{"zt":0,"info":"synthetic failure"}"#,
        ]);
        let mut client = SessionClient::for_test(base).unwrap();
        client.cookie = "synthetic-cookie".into();
        client.uid = "synthetic-user".into();
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("example.txt");
        fs::write(&source, b"content to split").unwrap();
        let result = client.upload_fragmented(
            "-1",
            source.to_str().unwrap(),
            FragmentMode::ByteSplit,
            &FragmentSplitPolicy::Parts { part_count: 2 },
            None,
            directory.path().to_str().unwrap(),
        );
        assert!(result.is_err());
        let requests = worker.join().unwrap();
        let body = requests[4].split("\r\n\r\n").nth(1).unwrap();
        let fields: BTreeMap<_, _> = reqwest::Url::parse(&format!("https://example.test/?{body}"))
            .unwrap()
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        assert_eq!(
            fields["folder_description"], "",
            "incomplete root is publicly marked complete"
        );
        assert!(directory
            .path()
            .join("fragment-uploads")
            .read_dir()
            .unwrap()
            .next()
            .is_some());
    }

    #[test]
    fn fragment_checkpoint_restores_remote_folders_and_completed_parts() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("actual-file.bin");
        fs::write(&source, b"actual file bytes").unwrap();
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ByteSplit, 2).unwrap();
        let root = directory.path().join("checkpoints");
        let mut checkpoint = FragmentCheckpoint::load_or_create(
            &root,
            "fixture-user",
            "-1",
            &source,
            &prepared.manifest,
        )
        .unwrap();
        checkpoint.state.root_id = Some("812".into());
        checkpoint.state.folders.insert(1, "813".into());
        checkpoint.state.uploaded.push(UploadedFragment {
            index: 1,
            binary_index: "01".into(),
            folder_id: "813".into(),
            file_id: "814".into(),
            uploaded_name: "part-1.bin".into(),
            share_url: "https://www.lanzouw.com/part1".into(),
            part_url: "part:actual-part-1".into(),
            bytes: 8,
        });
        checkpoint.save().unwrap();
        let restored = FragmentCheckpoint::load_or_create(
            &root,
            "fixture-user",
            "-1",
            &source,
            &prepared.manifest,
        )
        .unwrap();
        assert_eq!(restored.state.root_id.as_deref(), Some("812"));
        assert_eq!(restored.state.folders[&1], "813");
        assert_eq!(restored.state.uploaded[0].file_id, "814");
        assert!(restored.part_completed(1));
        assert!(!restored.part_completed(2));
        assert_eq!(restored.path, checkpoint.path);
    }

    #[test]
    fn fragment_checkpoint_does_not_reuse_another_account_or_changed_source() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("actual-file.bin");
        fs::write(&source, b"original bytes").unwrap();
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ByteSplit, 2).unwrap();
        let root = directory.path().join("checkpoints");
        let mut checkpoint = FragmentCheckpoint::load_or_create(
            &root,
            "fixture-user",
            "-1",
            &source,
            &prepared.manifest,
        )
        .unwrap();
        checkpoint.state.root_id = Some("812".into());
        checkpoint.save().unwrap();
        let other = FragmentCheckpoint::load_or_create(
            &root,
            "other-user",
            "-1",
            &source,
            &prepared.manifest,
        )
        .unwrap();
        assert!(other.state.root_id.is_none());
        fs::write(&source, b"changed source bytes").unwrap();
        let changed = PreparedFragments::prepare(&source, FragmentMode::ByteSplit, 2).unwrap();
        let fresh = FragmentCheckpoint::load_or_create(
            &root,
            "fixture-user",
            "-1",
            &source,
            &changed.manifest,
        )
        .unwrap();
        assert!(fresh.state.root_id.is_none());
        assert_ne!(fresh.path, checkpoint.path);
    }
}
