//! Verification-only draft: GitHub market repository identity and bindings.
//! Not linked into the Rust crate. Publishing/discovery integration is drafted separately.
use crate::{
    error::{CoreError, CoreResult},
    library::{atomic_write, validate_absolute_path},
};
use reqwest::{blocking::Client, redirect::Policy, Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GithubSession {
    pub login: String,
    pub bearer: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Association {
    pub repository_url: String,
    pub owner: String,
    pub name: String,
    pub repository_id: u64,
    pub default_branch: String,
    pub published: bool,
    #[serde(default)]
    pub initial_readme_allowed: bool,
    pub managed_paths: BTreeSet<String>,
}

fn failure() -> CoreError {
    CoreError::new(
        "github_market_error",
        "GitHub 仓库操作未完成，请检查账号及仓库状态",
        false,
    )
}
fn valid_login(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 39
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
fn valid_repo(value: &str) -> bool {
    value.starts_with("lzpmarket-")
        && value.len() > 10
        && value.len() <= 100
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
fn binding_path(root: &str, login: &str, project_id: &str) -> CoreResult<PathBuf> {
    if !valid_login(login)
        || project_id.is_empty()
        || project_id.len() > 100
        || !project_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || project_id == "."
        || project_id == ".."
    {
        return Err(failure());
    }
    Ok(validate_absolute_path(Path::new(root), "storageRoot")?
        .join("data")
        .join("library")
        .join("github-market-associations")
        .join(login.to_ascii_lowercase())
        .join(format!("{project_id}.json")))
}
pub(crate) fn load_binding(root: &str, login: &str, id: &str) -> CoreResult<Option<Association>> {
    let path = binding_path(root, login, id)?;
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| failure()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CoreError::io(error)),
    }
}
pub(crate) fn save_binding(
    root: &str,
    login: &str,
    id: &str,
    binding: &Association,
) -> CoreResult<()> {
    let bytes = serde_json::to_vec_pretty(binding).map_err(|_| failure())?;
    atomic_write(&binding_path(root, login, id)?, &bytes, false)
}

#[cfg(test)]
pub(crate) fn github_api_origin(origin: Option<&str>) -> CoreResult<String> {
    Ok(match origin {
        None => "https://api.github.com".to_owned(),
        Some(text) => {
            let url = reqwest::Url::parse(text).map_err(|_| failure())?;
            if url.scheme() != "http"
                || url.host_str() != Some("127.0.0.1")
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(failure());
            }
            text.trim_end_matches('/').to_owned()
        }
    })
}
#[cfg(not(test))]
pub(crate) fn github_api_origin(_origin: Option<&str>) -> CoreResult<String> {
    Ok("https://api.github.com".to_owned())
}
pub(crate) fn github_api_client() -> CoreResult<Client> {
    Client::builder()
        .user_agent("LanzouPlus-Market")
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| failure())
}

pub(crate) struct GithubClient<'a> {
    client: Client,
    origin: String,
    session: &'a GithubSession,
}
impl<'a> GithubClient<'a> {
    pub fn new(session: &'a GithubSession, #[cfg(test)] origin: Option<&str>) -> CoreResult<Self> {
        if !valid_login(&session.login) || session.bearer.is_empty() {
            return Err(failure());
        }
        #[cfg(test)]
        let origin = github_api_origin(origin)?;
        #[cfg(not(test))]
        let origin = github_api_origin(None)?;
        let client = github_api_client()?;
        Ok(Self {
            client,
            origin,
            session,
        })
    }
    pub fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> CoreResult<(StatusCode, Value)> {
        let mut request = self
            .client
            .request(method, format!("{}{}", self.origin, path))
            .header("Accept", "application/vnd.github+json")
            .bearer_auth(&self.session.bearer);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().map_err(|_| failure())?;
        let status = response.status();
        let value = response.json::<Value>().map_err(|_| failure())?;
        Ok((status, value))
    }
    pub fn json(&self, method: Method, path: &str, body: Option<Value>) -> CoreResult<Value> {
        let (status, value) = self.request(method, path, body)?;
        if !status.is_success() {
            return Err(failure());
        }
        Ok(value)
    }
    pub fn send_status(&self, method: Method, path: &str) -> CoreResult<StatusCode> {
        let response = self
            .client
            .request(method, format!("{}{}", self.origin, path))
            .header("Accept", "application/vnd.github+json")
            .bearer_auth(&self.session.bearer)
            .send()
            .map_err(|_| failure())?;
        Ok(response.status())
    }
    pub fn repository_path(&self, name: &str) -> CoreResult<String> {
        if !valid_repo(name) {
            return Err(failure());
        }
        Ok(format!("/repos/{}/{}", self.session.login, name))
    }
    pub fn binding(&self, repo: &Value) -> CoreResult<Association> {
        let owner = repo["owner"]["login"].as_str().ok_or_else(failure)?;
        let name = repo["name"].as_str().ok_or_else(failure)?;
        let id = repo["id"].as_u64().filter(|v| *v > 0).ok_or_else(failure)?;
        let branch = repo["default_branch"]
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or_else(failure)?;
        let url = repo["html_url"].as_str().ok_or_else(failure)?;
        if !owner.eq_ignore_ascii_case(&self.session.login)
            || !valid_repo(name)
            || repo["private"].as_bool() != Some(false)
            || !url.eq_ignore_ascii_case(&format!("https://github.com/{owner}/{name}"))
        {
            return Err(failure());
        }
        Ok(Association {
            repository_url: url.to_owned(),
            owner: owner.to_owned(),
            name: name.to_owned(),
            repository_id: id,
            default_branch: branch.to_owned(),
            published: false,
            initial_readme_allowed: false,
            managed_paths: BTreeSet::new(),
        })
    }
}

// Draft publisher: the caller supplies an OperationHandle so cancellation is
// checked before GitHub writes, including immediately before the final ref.
fn checkpoint(operation: Option<&crate::operation::OperationHandle>) -> CoreResult<()> {
    if let Some(operation) = operation {
        operation.check_cancelled()?;
    }
    Ok(())
}
fn object_id(value: &Value) -> CoreResult<String> {
    value["sha"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(failure)
}
fn package_files(
    document: &crate::lzpmarket_projects::ProjectDocument,
    fetcher: &dyn crate::lzpmarket_projects::AssetFetcher,
) -> CoreResult<std::collections::BTreeMap<String, Vec<u8>>> {
    use std::io::Read;
    let bytes = crate::lzpmarket_projects::package_project(document, &[], fetcher)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| failure())?;
    let mut result = std::collections::BTreeMap::new();
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(|_| failure())?;
        if file.is_dir() {
            continue;
        }
        let name = file.name().to_owned();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(CoreError::io)?;
        result.insert(name, bytes);
    }
    Ok(result)
}
fn same_content(path: &str, local: &[u8], remote: &[u8]) -> CoreResult<bool> {
    if path == "sources.lzp" {
        let local = crate::lzpmarket_protocol::decode(local)?;
        Ok(crate::lzpmarket_protocol::decode(remote).is_ok_and(|decoded| decoded == local))
    } else {
        Ok(local == remote)
    }
}
fn reference_component(value: &str, allow_slash: bool) -> String {
    let mut text = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (allow_slash && byte == b'/')
        {
            text.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(text, "%{byte:02X}");
        }
    }
    text
}
pub(crate) fn publish(
    client: &GithubClient<'_>,
    root: &str,
    id: &str,
    fetcher: &dyn crate::lzpmarket_projects::AssetFetcher,
    operation: Option<&crate::operation::OperationHandle>,
) -> CoreResult<Value> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let project = crate::lzpmarket_projects::ProjectStore::open(root)?.load(id)?;
    let files = package_files(&project, fetcher)?;
    let mut created = false;
    let mut binding = if let Some(bound) = load_binding(root, &client.session.login, id)? {
        bound
    } else {
        checkpoint(operation)?;
        let path = client.repository_path(&project.name)?;
        let (status, _) = client.request(Method::GET, &path, None)?;
        if status != StatusCode::NOT_FOUND {
            return Err(failure());
        }
        checkpoint(operation)?;
        let request = json!({"name":project.name,"description":project.metadata["description"],"private":false,"auto_init":true});
        let (status, response) = client
            .request(Method::POST, "/user/repos", Some(request))
            .map_err(|_| {
                CoreError::new(
                    "github_result_unconfirmed",
                    "仓库创建结果待核实，请先检查 GitHub",
                    false,
                )
            })?;
        if !status.is_success() {
            return Err(failure());
        }
        let mut bound = client.binding(&response).map_err(|_| {
            CoreError::new(
                "github_creation_unconfirmed",
                "仓库可能已创建，但返回身份无法确认，请先检查 GitHub",
                false,
            )
        })?;
        if !bound.name.eq_ignore_ascii_case(&project.name) {
            return Err(CoreError::new(
                "github_creation_unconfirmed",
                "仓库可能已创建，但返回名称不一致，请先检查 GitHub",
                false,
            ));
        }
        created = true;
        bound.initial_readme_allowed = true;
        save_binding(root, &client.session.login, id, &bound).map_err(|_| {
            CoreError::new(
                "github_binding_unsaved",
                "仓库已创建，但本机关联保存失败，请先检查 GitHub",
                false,
            )
        })?;
        bound
    };
    checkpoint(operation)?;
    let repo_path = client.repository_path(&binding.name)?;
    let current = client.binding(&client.json(Method::GET, &repo_path, None)?)?;
    if current.repository_id != binding.repository_id
        || !current.owner.eq_ignore_ascii_case(&binding.owner)
        || !current.name.eq_ignore_ascii_case(&binding.name)
    {
        return Err(failure());
    }
    let branch = reference_component(&current.default_branch, true);
    let reference = format!("{repo_path}/git/ref/heads/{branch}");
    let head = object_id(&client.json(Method::GET, &reference, None)?["object"])?;
    let commit = client.json(
        Method::GET,
        &format!(
            "{repo_path}/git/commits/{}",
            reference_component(&head, false)
        ),
        None,
    )?;
    let tree_id = object_id(&commit["tree"])?;
    let tree = client.json(
        Method::GET,
        &format!(
            "{repo_path}/git/trees/{}?recursive=1",
            reference_component(&tree_id, false)
        ),
        None,
    )?;
    if tree["truncated"].as_bool() != Some(false) {
        return Err(failure());
    }
    let mut remote = std::collections::BTreeMap::new();
    let mut remote_trees = std::collections::BTreeSet::new();
    for item in tree["tree"].as_array().ok_or_else(failure)? {
        let path = item["path"].as_str().ok_or_else(failure)?.to_owned();
        if item["type"] == "blob" {
            remote.insert(path, object_id(item)?);
        } else if item["type"] == "tree" {
            remote_trees.insert(path);
        }
    }
    for path in files.keys() {
        if remote.contains_key(path)
            && !binding.managed_paths.contains(path)
            && !(binding.initial_readme_allowed && path.eq_ignore_ascii_case("README.md"))
        {
            return Err(CoreError::new(
                "github_unmanaged_path",
                "远端已有非本工程管理的同名文件",
                false,
            ));
        }
        if remote_trees.contains(path) {
            return Err(CoreError::new(
                "github_unmanaged_path",
                "远端同名路径是目录，覆盖会丢弃其下非本工程管理的内容",
                false,
            ));
        }
        let mut ancestor = path.as_str();
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            if remote.contains_key(parent) && !binding.managed_paths.contains(parent) {
                return Err(CoreError::new(
                    "github_unmanaged_path",
                    "远端非本工程管理的文件占用了目标父路径",
                    false,
                ));
            }
            ancestor = parent;
        }
    }
    let mut changes = Vec::new();
    for (path, bytes) in &files {
        checkpoint(operation)?;
        if let Some(blob) = remote.get(path) {
            let existing = client.json(
                Method::GET,
                &format!("{repo_path}/git/blobs/{}", reference_component(blob, false)),
                None,
            )?;
            if existing["encoding"] != "base64" {
                return Err(failure());
            }
            let encoded = existing["content"]
                .as_str()
                .ok_or_else(failure)?
                .replace(['\r', '\n'], "");
            let existing = STANDARD.decode(encoded).map_err(|_| failure())?;
            if same_content(path, bytes, &existing)? {
                continue;
            }
        }
        let blob = client.json(
            Method::POST,
            &format!("{repo_path}/git/blobs"),
            Some(json!({"content":STANDARD.encode(bytes),"encoding":"base64"})),
        )?;
        changes.push(json!({"path":path,"mode":"100644","type":"blob","sha":object_id(&blob)?}));
    }
    for old in &binding.managed_paths {
        if !files.contains_key(old) && remote.contains_key(old) {
            changes.push(json!({"path":old,"mode":"100644","type":"blob","sha":null}));
        }
    }
    if changes.is_empty() {
        binding.default_branch = current.default_branch;
        binding.managed_paths = files.into_keys().collect();
        binding.published = true;
        binding.initial_readme_allowed = false;
        let binding_saved = save_binding(root, &client.session.login, id, &binding).is_ok();
        return Ok(
            json!({"status":"unchanged","published":true,"created":created,
            "repositoryUrl":binding.repository_url,"bindingSaved":binding_saved}),
        );
    }
    checkpoint(operation)?;
    let tree = client.json(
        Method::POST,
        &format!("{repo_path}/git/trees"),
        Some(json!({"base_tree":tree_id,"tree":changes})),
    )?;
    checkpoint(operation)?;
    let commit = client.json(
        Method::POST,
        &format!("{repo_path}/git/commits"),
        Some(
            json!({"message":"发布 LZPMarket 工程文件","tree":object_id(&tree)?,"parents":[head]}),
        ),
    )?;
    let new_commit = object_id(&commit)?;
    if object_id(&client.json(Method::GET, &reference, None)?["object"])? != head {
        return Err(CoreError::new(
            "github_branch_changed",
            "GitHub 分支已更新，请重新发布",
            true,
        ));
    }
    checkpoint(operation)?;
    let update = client.request(
        Method::PATCH,
        &format!("{repo_path}/git/refs/heads/{branch}"),
        Some(json!({"sha":new_commit,"force":false})),
    );
    let (status, response) = match update {
        Ok(value) => value,
        Err(_) => {
            return Ok(
                json!({"status":"unconfirmed","published":false,"created":created,"repositoryUrl":binding.repository_url}),
            )
        }
    };
    if !status.is_success() {
        return Err(CoreError::new(
            "github_branch_changed",
            "GitHub 分支更新失败，请检查仓库",
            true,
        ));
    }
    if object_id(&response["object"]).ok().as_deref() != Some(new_commit.as_str()) {
        return Ok(
            json!({"status":"unconfirmed","published":false,"created":created,"repositoryUrl":binding.repository_url}),
        );
    }
    binding.default_branch = current.default_branch;
    binding.managed_paths = files.into_keys().collect();
    binding.published = true;
    binding.initial_readme_allowed = false;
    if save_binding(root, &client.session.login, id, &binding).is_err() {
        return Ok(
            json!({"status":"published","published":true,"created":created,"repositoryUrl":binding.repository_url,"bindingSaved":false}),
        );
    }
    Ok(
        json!({"status":"published","published":true,"created":created,"repositoryUrl":binding.repository_url,"bindingSaved":true}),
    )
}

pub(crate) trait RepositoryReader {
    fn read(&self, root: &str, url: &str, force: bool) -> CoreResult<Value>;
}
pub(crate) struct NativeRepositoryReader;
impl RepositoryReader for NativeRepositoryReader {
    fn read(&self, root: &str, url: &str, force: bool) -> CoreResult<Value> {
        crate::lzpmarket::execute(crate::lzpmarket::LzpMarketAction::Read {
            storage_root: root.to_owned(),
            url: url.to_owned(),
            force,
        })
    }
}
fn imported_image(
    reference: &str,
    base: &reqwest::Url,
    root: &str,
    assets: &mut Vec<crate::lzpmarket_projects::ProjectAsset>,
    managed: &mut BTreeSet<String>,
    fetcher: &dyn crate::lzpmarket_projects::AssetFetcher,
) -> CoreResult<String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let resolved = base.join(reference).map_err(|_| failure())?;
    if resolved.scheme() != "https" {
        return Err(failure());
    }
    let url = resolved.to_string();
    if let Some(path) = url.strip_prefix(root) {
        let path = path.split(['?', '#']).next().unwrap_or("");
        managed.insert(crate::lzpmarket::safe_relative_path(path)?);
    }
    let bytes = fetcher.fetch(&url, crate::lzpmarket_package::MAX_ASSET_BYTES)?;
    let extension = crate::lzpmarket_projects::project_assets::extension(&bytes)?;
    let name = format!("assets/import-{}.{}", assets.len(), extension);
    assets.push(crate::lzpmarket_projects::ProjectAsset {
        path: name.clone(),
        file: String::new(),
        url: String::new(),
        bytes_base64: STANDARD.encode(bytes),
    });
    Ok(name)
}
fn portable_readme(
    text: &str,
    base: &reqwest::Url,
    root: &str,
    assets: &mut Vec<crate::lzpmarket_projects::ProjectAsset>,
    managed: &mut BTreeSet<String>,
    fetcher: &dyn crate::lzpmarket_projects::AssetFetcher,
) -> CoreResult<String> {
    let mut text = text.to_owned();
    for pattern in [
        r"!\[[^\]]*\]\(([^)\s]+)",
        r#"<img[^>]*\bsrc\s*=\s*["']([^"']+)["']"#,
    ] {
        let regex = regex::Regex::new(pattern).map_err(|_| failure())?;
        let mut output = String::new();
        let mut offset = 0;
        for capture in regex.captures_iter(&text) {
            let target = capture.get(1).ok_or_else(failure)?;
            output.push_str(&text[offset..target.start()]);
            output.push_str(&imported_image(
                target.as_str(),
                base,
                root,
                assets,
                managed,
                fetcher,
            )?);
            offset = target.end();
        }
        output.push_str(&text[offset..]);
        text = output;
    }
    Ok(text)
}
fn imported_project(
    root: &str,
    binding: &mut Association,
    reader: &dyn RepositoryReader,
    fetcher: &dyn crate::lzpmarket_projects::AssetFetcher,
    force: bool,
) -> CoreResult<crate::lzpmarket_projects::ProjectDocument> {
    let snapshot = reader.read(root, &binding.repository_url, force)?;
    if snapshot["sourcesLoaded"] != true {
        return Err(failure());
    }
    let mut metadata = snapshot["metadata"].clone();
    let metadata_object = metadata.as_object_mut().ok_or_else(failure)?;
    if metadata_object.get("name").and_then(Value::as_str) != Some(binding.name.as_str()) {
        return Err(failure());
    }
    let raw_root = snapshot["rawRoot"].as_str().ok_or_else(failure)?;
    let base = reqwest::Url::parse(raw_root).map_err(|_| failure())?;
    let readme_path = metadata_object
        .get("readme")
        .and_then(Value::as_str)
        .unwrap_or("README.md")
        .to_owned();
    let source_path = metadata_object
        .get("sources")
        .and_then(Value::as_str)
        .unwrap_or("sources.lzp")
        .to_owned();
    let mut managed = BTreeSet::from([
        "lzpmarket.json".to_owned(),
        crate::lzpmarket::safe_relative_path(&readme_path)?,
        crate::lzpmarket::safe_relative_path(&source_path)?,
    ]);
    let mut assets = Vec::new();
    for key in ["icon", "publisherAvatar"] {
        let reference = metadata_object
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !reference.is_empty() {
            let path = imported_image(
                &reference,
                &base,
                raw_root,
                &mut assets,
                &mut managed,
                fetcher,
            )?;
            metadata_object.insert(key.to_owned(), Value::String(path));
        }
    }
    let readme_base = base.join(&readme_path).map_err(|_| failure())?;
    let readme = portable_readme(
        snapshot["readme"].as_str().ok_or_else(failure)?,
        &readme_base,
        raw_root,
        &mut assets,
        &mut managed,
        fetcher,
    )?;
    metadata_object.insert("readme".to_owned(), json!("README.md"));
    metadata_object.insert("sources".to_owned(), json!("sources.lzp"));
    let project_id = format!("gh-{:032x}", rand::random::<u128>());
    let mut document = crate::lzpmarket_projects::ProjectDocument::from_value(
        &project_id,
        json!({
            "schema":1,"id":project_id,"name":binding.name,"metadata":metadata,
            "sourcesJson":snapshot["sourceJson"],"readme":readme,"assets":assets
        }),
    )?;
    document.resolve_portable_assets(fetcher)?;
    document.normalize()?;
    binding.managed_paths = managed;
    binding.published = true;
    Ok(document)
}
pub(crate) fn discover(
    client: &GithubClient<'_>,
    root: &str,
    force: bool,
    reader: &dyn RepositoryReader,
    fetcher: &dyn crate::lzpmarket_projects::AssetFetcher,
    operation: Option<&crate::operation::OperationHandle>,
) -> CoreResult<Value> {
    let store = crate::lzpmarket_projects::ProjectStore::open(root)?;
    let mut found = 0u32;
    let mut added = 0u32;
    let mut kept = 0u32;
    let mut failed = 0u32;
    let mut failures = Vec::new();
    let mut seen = BTreeSet::new();
    let mut page = 1u32;
    loop {
        checkpoint(operation)?;
        let rows = client.json(
            Method::GET,
            &format!("/user/repos?affiliation=owner&visibility=public&per_page=100&page={page}"),
            None,
        )?;
        let rows = rows.as_array().ok_or_else(failure)?;
        for row in rows {
            checkpoint(operation)?;
            let Ok(mut binding) = client.binding(row) else {
                continue;
            };
            if !seen.insert(binding.repository_id) {
                continue;
            }
            found += 1;
            let result = (|| -> CoreResult<bool> {
                let imported = imported_project(root, &mut binding, reader, fetcher, force)?;
                checkpoint(operation)?;
                let projects = store.list()?;
                for item in projects["projects"].as_array().ok_or_else(failure)? {
                    let id = item["id"].as_str().ok_or_else(failure)?;
                    let previous = load_binding(root, &client.session.login, id)?;
                    if let Some(previous) = previous {
                        if previous.repository_id == binding.repository_id {
                            binding.managed_paths = previous.managed_paths;
                            save_binding(root, &client.session.login, id, &binding)?;
                            return Ok(false);
                        }
                        if previous
                            .repository_url
                            .eq_ignore_ascii_case(&binding.repository_url)
                        {
                            return Err(CoreError::new(
                                "github_repository_changed",
                                "仓库身份已变化，请检查后重新关联",
                                false,
                            ));
                        }
                    }
                }
                store.save(imported.clone())?;
                if let Err(error) =
                    save_binding(root, &client.session.login, &imported.id, &binding)
                {
                    store.delete(&imported.id)?;
                    return Err(error);
                }
                Ok(true)
            })();
            checkpoint(operation)?;
            match result {
                Ok(true) => added += 1,
                Ok(false) => kept += 1,
                Err(error) => {
                    failed += 1;
                    let message = if error.code == "github_repository_changed" {
                        "仓库身份已变化，请检查后重新关联"
                    } else {
                        "仓库读取或校验失败"
                    };
                    failures.push(json!({"repository":binding.name,"repositoryUrl":binding.repository_url,"message":message}));
                }
            }
        }
        if rows.len() < 100 {
            break;
        }
        page += 1;
    }
    Ok(json!({"found":found,"added":added,"kept":kept,"failed":failed,"failures":failures}))
}
pub(crate) fn binding_status(root: &str, login: &str, id: &str) -> CoreResult<Value> {
    let _ = crate::lzpmarket_projects::ProjectStore::open(root)?.load(id)?;
    match load_binding(root, login, id)? {
        Some(binding) => Ok(
            json!({"associated":true,"repositoryId":binding.repository_id,
            "repositoryUrl":binding.repository_url,"owner":binding.owner,"name":binding.name,
            "defaultBranch":binding.default_branch,"published":binding.published}),
        ),
        None => Ok(json!({"associated":false})),
    }
}
pub(crate) fn associate(
    client: &GithubClient<'_>,
    root: &str,
    id: &str,
    repository: &str,
    reader: &dyn RepositoryReader,
    fetcher: &dyn crate::lzpmarket_projects::AssetFetcher,
) -> CoreResult<Value> {
    let project = crate::lzpmarket_projects::ProjectStore::open(root)?.load(id)?;
    if !project.name.eq_ignore_ascii_case(repository) {
        return Err(CoreError::invalid(format!(
            "工程名“{}”与仓库名“{}”不一致，请在工程设置中统一名称后重试",
            project.name, repository
        )));
    }
    let repo = client.json(Method::GET, &client.repository_path(repository)?, None)?;
    let mut binding = client.binding(&repo)?;
    if !binding.name.eq_ignore_ascii_case(repository) {
        return Err(failure());
    }
    let previous = load_binding(root, &client.session.login, id)?;
    let _ = imported_project(root, &mut binding, reader, fetcher, true)?;
    if let Some(previous) = previous.filter(|p| p.repository_id == binding.repository_id) {
        binding.managed_paths = previous.managed_paths;
    }
    save_binding(root, &client.session.login, id, &binding)?;
    Ok(
        json!({"repositoryId":binding.repository_id,"repositoryUrl":binding.repository_url,"defaultBranch":binding.default_branch}),
    )
}

// Used only by contract tests: the real MarketStore still performs metadata,
// source and README parsing; transport redirects raw GitHub file reads to the
// already-validated loopback fixture. Production never accepts this origin.
#[cfg(test)]
pub(crate) struct LoopbackRepositoryReader {
    pub origin: String,
}
#[cfg(test)]
struct LoopbackRawTransport {
    origin: String,
}
#[cfg(test)]
impl crate::lzpmarket::Transport for LoopbackRawTransport {
    fn get(
        &self,
        url: &str,
        limit: usize,
        _fresh: bool,
        validate: &dyn Fn(&[u8]) -> CoreResult<()>,
    ) -> CoreResult<Vec<u8>> {
        use std::io::Read;
        let raw = reqwest::Url::parse(url).map_err(|_| failure())?;
        if raw.scheme() != "https" || raw.host_str() != Some("raw.githubusercontent.com") {
            return Err(failure());
        }
        let endpoint = format!("{}/raw{}", self.origin, raw.path());
        let response = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| failure())?
            .get(endpoint)
            .send()
            .map_err(|_| failure())?;
        if !response.status().is_success() {
            return Err(failure());
        }
        let mut bytes = Vec::new();
        response
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(CoreError::io)?;
        if bytes.len() > limit {
            return Err(failure());
        }
        validate(&bytes)?;
        Ok(bytes)
    }
}
#[cfg(test)]
impl RepositoryReader for LoopbackRepositoryReader {
    fn read(&self, root: &str, url: &str, force: bool) -> CoreResult<Value> {
        let target = crate::lzpmarket::canonical_target(url)?;
        let store = crate::lzpmarket::MarketStore::open(
            root,
            Box::new(LoopbackRawTransport {
                origin: self.origin.clone(),
            }),
        )?;
        store.read(&target, force)?.read_json(&target)
    }
}
