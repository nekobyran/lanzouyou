//! Local LZPMarket **projects**: the authoring draft a publisher keeps on disk
//! before the repository is uploaded to GitHub.
//!
//! A project is one JSON document under `<storageRoot>/projects/<id>.json` that
//! carries the metadata object, the plaintext `v: 2` source JSON, the README and
//! the asset list. The stored document is plain JSON: a project export is never
//! encrypted, and only the published archive seals its source file, which
//! [`crate::lzpmarket_package`] owns.
//!
//! Boundaries that matter:
//!
//! * The unique [`crate::lzpmarket::RepositoryMetadata`] type stays the only
//!   metadata model. A project persists that type's JSON shape as a
//!   [`serde_json::Value`], and every save/import re-validates it by parsing the
//!   bytes with `RepositoryMetadata::parse`, so a project and a published
//!   repository can never disagree about which fields exist.
//! * Assets are resolved from a local file or from an HTTPS URL. Remote reads go
//!   through an injected [`AssetFetcher`] so the client can route them through
//!   the core's existing safe URL/DNS flow instead of this module inventing a
//!   second one.
//! * A published archive always names its source file `sources.lzp` and its
//!   README `README.md`, so build and read stay symmetric.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::{CoreError, CoreResult},
    library::{atomic_write, validate_absolute_path},
    lzpmarket::{RepositoryMetadata, RepositoryTarget},
    lzpmarket_package::{self, MarketAsset, MarketPackageParts},
    lzpmarket_protocol as protocol,
};

#[path = "lzpmarket_project_assets.rs"]
pub(crate) mod project_assets;

/// Project document schema accepted by this module.
pub(crate) const PROJECT_SCHEMA: i64 = 1;
/// Directory under the storage root that holds one file per project.
pub(crate) const PROJECT_DIRECTORY: &str = "projects";
/// Bounded project document size on disk. A portable project carries its
/// images as base64, so the ceiling spans the shared 64 MiB package asset
/// budget in its base64 spelling plus the source, metadata and README room.
pub(crate) const MAX_PROJECT_BYTES: usize =
    protocol::MAX_SOURCE_BYTES + (lzpmarket_package::MAX_ASSETS_BYTES / 3) * 4 + 8 * 1024 * 1024;
/// Bounded single local asset size.
pub(crate) const MAX_LOCAL_ASSET_BYTES: usize = 16 * 1024 * 1024;
/// Bounded project id length. A project id defaults to the repository name
/// when an archive is imported without an explicit id, so this must not be
/// shorter than the 100-character GitHub repository name limit.
const MAX_ID_CHARS: usize = 100;
/// Bounded repository name length, aligned with the GitHub repository limit.
const MAX_NAME_CHARS: usize = 100;
/// The one asset extension an auto-downloaded repository icon uses.
const ICON_ASSET_STEM: &str = "icon";
/// The one asset extension an auto-imported README image uses.
const README_ASSET_STEM: &str = "readme";

// ---------------------------------------------------------------------------
// Injected remote asset reader
// ---------------------------------------------------------------------------

/// Reads one HTTPS asset. The production implementation lives with the client,
/// which already owns the core's URL/DNS safety flow; tests inject a fixture.
pub(crate) trait AssetFetcher: Send + Sync {
    /// Reads at most `limit` bytes of the asset at `url`.
    fn fetch(&self, url: &str, limit: usize) -> CoreResult<Vec<u8>>;
}

/// The production [`AssetFetcher`]: every URL is read through the core's own
/// image pipeline, so an asset is validated, DNS-pinned and decoded exactly like
/// any other library image instead of this module opening its own socket.
pub(crate) struct NativeAssetFetcher;

impl AssetFetcher for NativeAssetFetcher {
    fn fetch(&self, url: &str, limit: usize) -> CoreResult<Vec<u8>> {
        let asset = crate::library::fetch_asset(url, crate::library::AssetPurpose::Image)?;
        let bytes = STANDARD
            .decode(asset.bytes_base64.as_bytes())
            .map_err(|_| CoreError::parse("图片内容不是有效的 base64"))?;
        if bytes.len() > limit {
            return Err(CoreError::invalid("工程图片超过容量上限"));
        }
        Ok(bytes)
    }
}

// ---------------------------------------------------------------------------
// JSON FFI surface
// ---------------------------------------------------------------------------

/// One `lzp_market` request body for the local `projects` subcommand.
#[derive(Clone, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LzpMarketProjectsAction {
    GithubDiscover {
        storage_root: String,
        github_session: crate::github_market_projects::GithubSession,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        operation_id: Option<String>,
        #[cfg(test)]
        #[serde(default)]
        test_origin: Option<String>,
    },
    GithubAssociate {
        storage_root: String,
        id: String,
        repository: String,
        github_session: crate::github_market_projects::GithubSession,
        #[cfg(test)]
        #[serde(default)]
        test_origin: Option<String>,
    },
    GithubBinding {
        storage_root: String,
        id: String,
        login: String,
    },
    GithubPublish {
        storage_root: String,
        id: String,
        github_session: crate::github_market_projects::GithubSession,
        #[serde(default)]
        operation_id: Option<String>,
        #[cfg(test)]
        #[serde(default)]
        test_origin: Option<String>,
    },
    /// Lists stored projects without reading their bodies.
    List { storage_root: String },
    /// Reads one stored project.
    Load { storage_root: String, id: String },
    /// Creates or replaces one project after validating the document.
    Save {
        storage_root: String,
        id: String,
        document: Value,
    },
    /// Removes one stored project.
    Delete { storage_root: String, id: String },
    /// Imports a plaintext project document from a file.
    ImportPlain {
        storage_root: String,
        path: String,
        #[serde(default)]
        id: Option<String>,
    },
    /// Writes one project as a plaintext document.
    ExportPlain {
        storage_root: String,
        id: String,
        destination: String,
    },
    /// Builds the standard repository ZIP for one project.
    ///
    /// An empty `sourceIds` publishes the whole source document; otherwise only
    /// the named top-level sources are kept, in the document's own order.
    Package {
        storage_root: String,
        id: String,
        destination: String,
        #[serde(default)]
        source_ids: Vec<String>,
    },
    /// Imports a standard repository ZIP back into a project document.
    ImportPackage {
        storage_root: String,
        path: String,
        #[serde(default)]
        id: Option<String>,
    },
}

/// Dispatches one local-project action. `fetcher` resolves any asset that only
/// exists as an HTTPS URL: packaging reads it directly, and saving/importing a
/// project downloads it once so the stored document stays portable.
pub(crate) fn execute(
    action: LzpMarketProjectsAction,
    fetcher: &dyn AssetFetcher,
    operation: Option<&crate::operation::OperationHandle>,
) -> CoreResult<Value> {
    use crate::github_market_projects as github;
    match action {
        LzpMarketProjectsAction::GithubBinding {
            storage_root,
            id,
            login,
        } => github::binding_status(&storage_root, &login, &id),
        LzpMarketProjectsAction::GithubDiscover {
            storage_root,
            github_session,
            force,
            operation_id: _,
            #[cfg(test)]
            test_origin,
        } => {
            let client = github::GithubClient::new(
                &github_session,
                #[cfg(test)]
                test_origin.as_deref(),
            )?;
            let reader = github_reader(
                #[cfg(test)]
                test_origin.as_deref(),
            );
            github::discover(
                &client,
                &storage_root,
                force,
                reader.as_ref(),
                fetcher,
                operation,
            )
        }
        LzpMarketProjectsAction::GithubAssociate {
            storage_root,
            id,
            repository,
            github_session,
            #[cfg(test)]
            test_origin,
        } => {
            let client = github::GithubClient::new(
                &github_session,
                #[cfg(test)]
                test_origin.as_deref(),
            )?;
            let reader = github_reader(
                #[cfg(test)]
                test_origin.as_deref(),
            );
            github::associate(
                &client,
                &storage_root,
                &id,
                &repository,
                reader.as_ref(),
                fetcher,
            )
        }
        LzpMarketProjectsAction::GithubPublish {
            storage_root,
            id,
            github_session,
            operation_id: _,
            #[cfg(test)]
            test_origin,
        } => {
            let client = github::GithubClient::new(
                &github_session,
                #[cfg(test)]
                test_origin.as_deref(),
            )?;
            github::publish(&client, &storage_root, &id, fetcher, operation)
        }
        LzpMarketProjectsAction::List { storage_root } => ProjectStore::open(&storage_root)?.list(),
        LzpMarketProjectsAction::Load { storage_root, id } => {
            let document = ProjectStore::open(&storage_root)?.load(&id)?;
            to_json(document)
        }
        LzpMarketProjectsAction::Save {
            storage_root,
            id,
            document,
        } => {
            // A saved project must already be portable, so a repository icon or
            // README image that only exists as a URL is downloaded now and kept
            // as embedded bytes.
            let mut document = ProjectDocument::from_value(&id, document)?;
            document.resolve_portable_assets(fetcher)?;
            document.normalize()?;
            let saved = ProjectStore::open(&storage_root)?.save(document)?;
            to_json(saved)
        }
        LzpMarketProjectsAction::Delete { storage_root, id } => {
            ProjectStore::open(&storage_root)?.delete(&id)?;
            Ok(serde_json::json!({"deleted": true, "id": id}))
        }
        LzpMarketProjectsAction::ImportPlain {
            storage_root,
            path,
            id,
        } => {
            let bytes = read_bounded(Path::new(&path), MAX_PROJECT_BYTES, "工程文件超过容量上限")?;
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| CoreError::parse("工程文件不是合法 JSON"))?;
            let mut document =
                ProjectDocument::from_value(id.as_deref().unwrap_or_default(), value)?;
            document.resolve_portable_assets(fetcher)?;
            document.normalize()?;
            to_json(ProjectStore::open(&storage_root)?.save(document)?)
        }
        LzpMarketProjectsAction::ExportPlain {
            storage_root,
            id,
            destination,
        } => {
            // Bring every file/URL asset in as embedded bytes first, so the
            // exported document is portable on its own and still republishes
            // the exact images after the original files are deleted.
            let mut document = ProjectStore::open(&storage_root)?.load(&id)?;
            document.resolve_portable_assets(fetcher)?;
            document.normalize()?;
            // A project export stays plaintext; only a published archive seals.
            let bytes = serialize_pretty(&document)?;
            write_file(Path::new(&destination), &bytes)?;
            Ok(serde_json::json!({
                "id": document.id,
                "destination": destination,
                "bytesWritten": bytes.len(),
                "encrypted": false,
            }))
        }
        LzpMarketProjectsAction::Package {
            storage_root,
            id,
            destination,
            source_ids,
        } => {
            let document = ProjectStore::open(&storage_root)?.load(&id)?;
            let archive = package_project(&document, &source_ids, fetcher)?;
            write_file(Path::new(&destination), &archive)?;
            Ok(serde_json::json!({
                "id": document.id,
                "destination": destination,
                "bytesWritten": archive.len(),
                "sourceCount": selected_source_count(&document.sources_json, &source_ids)?,
            }))
        }
        LzpMarketProjectsAction::ImportPackage {
            storage_root,
            path,
            id,
        } => {
            let bytes = read_bounded(
                Path::new(&path),
                lzpmarket_package::MAX_ARCHIVE_BYTES,
                "仓库 ZIP 超过容量上限",
            )?;
            let parts = lzpmarket_package::read_market_package(&bytes)?;
            let document = ProjectDocument::from_package(id.as_deref().unwrap_or_default(), parts)?;
            to_json(ProjectStore::open(&storage_root)?.save(document)?)
        }
    }
}

fn github_reader(
    #[cfg(test)] origin: Option<&str>,
) -> Box<dyn crate::github_market_projects::RepositoryReader> {
    #[cfg(test)]
    if let Some(origin) = origin {
        return Box::new(crate::github_market_projects::LoopbackRepositoryReader {
            origin: origin.trim_end_matches('/').to_owned(),
        });
    }
    Box::new(crate::github_market_projects::NativeRepositoryReader)
}

// ---------------------------------------------------------------------------
// Project document
// ---------------------------------------------------------------------------

/// One authoring draft: metadata plus the plaintext sources, README and assets
/// it will be published with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectDocument {
    #[serde(default = "project_schema")]
    pub(crate) schema: i64,
    #[serde(default)]
    pub(crate) id: String,
    /// The GitHub repository name the project publishes to.
    #[serde(default)]
    pub(crate) name: String,
    /// The `lzpmarket.json` body, validated through
    /// [`RepositoryMetadata::parse`].
    pub(crate) metadata: Value,
    /// The plaintext `v: 2` source JSON, as UTF-8 text.
    pub(crate) sources_json: String,
    #[serde(default)]
    pub(crate) readme: String,
    /// Optional project asset used as the README when `readme` is blank; the
    /// packaged `README.md` then embeds that asset.
    #[serde(default)]
    pub(crate) readme_image: String,
    #[serde(default)]
    pub(crate) assets: Vec<ProjectAsset>,
    #[serde(default)]
    pub(crate) created_at: u64,
    #[serde(default)]
    pub(crate) updated_at: u64,
}

/// One asset of a project: a path inside the published `assets/` tree plus
/// exactly one source for its bytes.
///
/// A local `file` and an HTTPS `url` are read at package time. Embedded
/// `bytesBase64` is the portable form: the bytes travel inside the plaintext
/// project document, so an export/import round trip keeps the image even after
/// its original file is gone. The three sources are mutually exclusive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectAsset {
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) file: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) bytes_base64: String,
}

impl ProjectDocument {
    /// Reads a request document and validates everything a publisher depends
    /// on. An explicit caller id wins over the body's own id, exactly like
    /// [`Self::from_package`]; the body id is only the fallback when the caller
    /// supplied none.
    pub(crate) fn from_value(id_hint: &str, value: Value) -> CoreResult<Self> {
        let mut document: Self =
            serde_json::from_value(value).map_err(|_| CoreError::parse("工程文档结构无效"))?;
        let hint = id_hint.trim();
        if !hint.is_empty() {
            document.id = hint.to_owned();
        }
        // Structure only: a request may still carry a URL or local README image
        // that the caller turns into a portable asset before the final check.
        document.validate_structure()?;
        Ok(document)
    }

    /// Builds a project from a standard repository archive, so an imported
    /// repository can be edited and republished.
    pub(crate) fn from_package(id_hint: &str, parts: MarketPackageParts) -> CoreResult<Self> {
        let sources_json = String::from_utf8(parts.sources)
            .map_err(|_| CoreError::parse("源文档不是有效的 UTF-8 JSON"))?;
        let readme = String::from_utf8(parts.readme)
            .map_err(|_| CoreError::parse("README 不是有效的 UTF-8 文本"))?;
        let name = parts
            .metadata
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // A caller-supplied id wins; otherwise the repository name is the
        // natural local identity, which keeps an imported repository editable.
        let id = if id_hint.trim().is_empty() {
            name.clone()
        } else {
            id_hint.trim().to_owned()
        };
        let mut document = Self {
            schema: PROJECT_SCHEMA,
            id,
            name,
            metadata: parts.metadata,
            sources_json,
            readme,
            readme_image: String::new(),
            // The imported bytes exist only inside the archive, so they are
            // carried as embedded base64: a re-package and a plain export both
            // keep the exact image without the user re-pointing at a file.
            assets: parts
                .assets
                .into_iter()
                .map(|asset| ProjectAsset {
                    path: asset.path,
                    file: String::new(),
                    url: String::new(),
                    bytes_base64: project_assets::encode(&asset.bytes),
                })
                .collect(),
            created_at: 0,
            updated_at: 0,
        };
        document.normalize()?;
        Ok(document)
    }

    /// Structural validation only: id, repository name, metadata, source
    /// document and asset list, plus the embedded creation timestamp.
    ///
    /// This deliberately does not require `readmeImage` to already be a
    /// project asset, because a request may legitimately arrive with a URL or a
    /// local path that [`Self::resolve_portable_assets`] then turns into one.
    pub(crate) fn validate_structure(&mut self) -> CoreResult<()> {
        // `schema` may be omitted (the serde default supplies 1), but an
        // explicit value that is not 1 is a document from a newer format and is
        // refused instead of being silently rewritten.
        if self.schema != PROJECT_SCHEMA {
            return Err(CoreError::invalid("工程文档 schema 不受支持"));
        }
        validate_project_id(&self.id)?;
        if self.name.trim().is_empty() {
            self.name = self
                .metadata
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
        }
        if self.name.trim().is_empty() {
            return Err(CoreError::invalid("工程缺少仓库名称"));
        }
        if self.name.chars().count() > MAX_NAME_CHARS {
            return Err(CoreError::invalid("工程仓库名称过长"));
        }
        self.metadata = validate_metadata(&self.metadata, &self.name)?;
        validate_source_document(&self.sources_json)?;
        self.assets = normalize_assets(&self.assets)?;
        if self.created_at == 0 {
            self.created_at = now_ms();
        }
        self.schema = PROJECT_SCHEMA;
        Ok(())
    }

    /// Final validation of the portable document: the structure plus a
    /// resolvable README image reference, and a refreshed update timestamp.
    ///
    /// A README image that names a project asset is the published form; a URL
    /// or an absolute local path is the authoring form that packaging
    /// materializes first.
    pub(crate) fn normalize(&mut self) -> CoreResult<()> {
        self.validate_structure()?;
        if !self.readme_image.trim().is_empty() {
            let wanted = self.readme_image.trim();
            let resolvable = self.assets.iter().any(|asset| asset.path == wanted)
                || wanted.starts_with("https://")
                || Path::new(wanted).is_absolute();
            if !resolvable {
                return Err(CoreError::invalid(
                    "工程 README 图片必须是资源路径、HTTPS 链接或绝对路径",
                ));
            }
            self.readme_image = wanted.to_owned();
        }
        self.updated_at = now_ms();
        Ok(())
    }

    /// The README bytes the archive carries. A blank text README with a
    /// `readmeImage` becomes a Markdown document that embeds that asset, so the
    /// published `README.md` is still a real Markdown file.
    pub(crate) fn readme_bytes(&self) -> CoreResult<Vec<u8>> {
        if !self.readme.trim().is_empty() {
            return Ok(self.readme.as_bytes().to_vec());
        }
        if self.readme_image.is_empty() {
            return Err(CoreError::invalid("工程缺少 README 文本或 README 图片"));
        }
        let name = self
            .readme_image
            .rsplit('/')
            .next()
            .unwrap_or(self.readme_image.as_str());
        Ok(format!("# {}\n\n![{}]({})\n", self.name, name, self.readme_image).into_bytes())
    }

    /// Makes the document portable: every asset keeps its bytes inside the
    /// plaintext document, and a repository icon or README image that was only
    /// a URL becomes a real embedded asset.
    ///
    /// Called before a project is stored (save/import), so an exported project
    /// still publishes the exact images after the original file is deleted.
    pub(crate) fn resolve_portable_assets(&mut self, fetcher: &dyn AssetFetcher) -> CoreResult<()> {
        self.embed_asset_sources(fetcher)?;
        self.materialize_metadata_icon(fetcher)?;
        self.materialize_readme_image(fetcher)?;
        Ok(())
    }

    /// Reads every file/URL asset into embedded base64 and clears the reference
    /// it came from, so an exported document keeps the exact image bytes and
    /// every asset stays on exactly one source.
    fn embed_asset_sources(&mut self, fetcher: &dyn AssetFetcher) -> CoreResult<()> {
        for asset in &mut self.assets {
            if !asset.bytes_base64.trim().is_empty() {
                asset.file.clear();
                asset.url.clear();
                continue;
            }
            let bytes = read_project_asset(asset, fetcher)?;
            asset.bytes_base64 = project_assets::encode(&bytes);
            asset.file.clear();
            asset.url.clear();
        }
        Ok(())
    }

    /// Downloads a `metadata.icon` that is an HTTPS URL and declares it as an
    /// `assets/icon.<format>` asset, so the published icon is repository-local.
    fn materialize_metadata_icon(&mut self, fetcher: &dyn AssetFetcher) -> CoreResult<()> {
        let icon = self
            .metadata
            .get("icon")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !icon.starts_with("https://") {
            return Ok(());
        }
        if self.assets.iter().any(|asset| asset.path == icon) {
            return Ok(());
        }
        let bytes = fetcher.fetch(&icon, MAX_LOCAL_ASSET_BYTES)?;
        if bytes.is_empty() {
            return Err(CoreError::invalid("工程图标链接返回了空内容"));
        }
        let extension = project_assets::extension(&bytes)?;
        let path = self.take_asset_path(ICON_ASSET_STEM, extension);
        self.assets.push(ProjectAsset {
            path: path.clone(),
            file: String::new(),
            url: String::new(),
            bytes_base64: project_assets::encode(&bytes),
        });
        let mut object = self
            .metadata
            .as_object()
            .cloned()
            .ok_or_else(|| CoreError::invalid("仓库元数据必须是 JSON 对象"))?;
        object.insert("icon".to_owned(), Value::String(path));
        self.metadata = Value::Object(object);
        Ok(())
    }

    /// Reads a URL or local `readmeImage` into an `assets/readme.<format>` asset
    /// and points `readmeImage` at the embedded path, so a blank-text README can
    /// still publish a real local Markdown image reference.
    fn materialize_readme_image(&mut self, fetcher: &dyn AssetFetcher) -> CoreResult<()> {
        let wanted = self.readme_image.trim().to_owned();
        if wanted.is_empty() || wanted.starts_with(lzpmarket_package::ASSETS_PREFIX) {
            return Ok(());
        }
        let bytes = if wanted.starts_with("https://") {
            let bytes = fetcher.fetch(&wanted, MAX_LOCAL_ASSET_BYTES)?;
            if bytes.is_empty() {
                return Err(CoreError::invalid("工程 README 图片链接返回了空内容"));
            }
            bytes
        } else {
            let path = Path::new(&wanted);
            if !path.is_absolute() {
                return Err(CoreError::invalid(
                    "工程 README 图片必须是资源路径、HTTPS 链接或绝对路径",
                ));
            }
            read_bounded(path, MAX_LOCAL_ASSET_BYTES, "工程图片超过容量上限")?
        };
        let extension = project_assets::extension(&bytes)?;
        let path = self.take_asset_path(README_ASSET_STEM, extension);
        self.assets.push(ProjectAsset {
            path: path.clone(),
            file: String::new(),
            url: String::new(),
            bytes_base64: project_assets::encode(&bytes),
        });
        self.readme_image = path;
        Ok(())
    }

    /// First free `assets/<stem>.<extension>` path that the document does not
    /// already declare.
    fn take_asset_path(&self, stem: &str, extension: &str) -> String {
        let taken: HashSet<String> = self.assets.iter().map(|asset| asset.path.clone()).collect();
        project_assets::free_path(lzpmarket_package::ASSETS_PREFIX, stem, extension, &taken)
    }
}

fn project_schema() -> i64 {
    PROJECT_SCHEMA
}

// ---------------------------------------------------------------------------
// Project storage
// ---------------------------------------------------------------------------

/// Owns one storage root and reads/writes one file per project.
pub(crate) struct ProjectStore {
    directory: PathBuf,
}

impl ProjectStore {
    pub(crate) fn open(storage_root: &str) -> CoreResult<Self> {
        let path = validate_absolute_path(Path::new(storage_root), "storageRoot")?;
        Ok(Self {
            directory: path.join(PROJECT_DIRECTORY),
        })
    }

    fn path_for(&self, id: &str) -> CoreResult<PathBuf> {
        validate_project_id(id)?;
        Ok(self.directory.join(format!("{id}.json")))
    }

    /// Lists the stored projects, newest first by `updatedAt`, reading only the
    /// small identity fields rather than the whole document.
    pub(crate) fn list(&self) -> CoreResult<Value> {
        let mut items: Vec<ProjectSummary> = Vec::new();
        if self.directory.is_dir() {
            let entries = std::fs::read_dir(&self.directory).map_err(CoreError::io)?;
            for entry in entries {
                let entry = entry.map_err(CoreError::io)?;
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                    continue;
                };
                if validate_project_id(stem).is_err() {
                    continue;
                }
                // One unreadable or oversized stray file must not hide the
                // rest of the library, so it is skipped instead of aborting.
                let Ok(bytes) = read_bounded(&path, MAX_PROJECT_BYTES, "工程文件超过容量上限")
                else {
                    continue;
                };
                let Ok(document) = serde_json::from_slice::<ProjectDocument>(&bytes) else {
                    continue;
                };
                items.push(ProjectSummary {
                    id: document.id,
                    name: document.name,
                    version: document
                        .metadata
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    updated_at: document.updated_at,
                });
            }
        }
        items.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(serde_json::json!({"projects": items}))
    }

    /// Reads and re-validates one stored project.
    pub(crate) fn load(&self, id: &str) -> CoreResult<ProjectDocument> {
        let path = self.path_for(id)?;
        if !path.is_file() {
            return Err(project_missing());
        }
        let bytes = read_bounded(&path, MAX_PROJECT_BYTES, "工程文件超过容量上限")?;
        let mut document: ProjectDocument =
            serde_json::from_slice(&bytes).map_err(|_| CoreError::parse("工程文件已损坏"))?;
        // Re-validate on read so a hand-edited file cannot smuggle an invalid
        // source document or metadata body into a later package.
        document.normalize()?;
        Ok(document)
    }

    /// Writes one project atomically, creating the directory when needed.
    pub(crate) fn save(&self, document: ProjectDocument) -> CoreResult<ProjectDocument> {
        let path = self.path_for(&document.id)?;
        let bytes = serialize_pretty(&document)?;
        atomic_write(&path, &bytes, false)?;
        Ok(document)
    }

    pub(crate) fn delete(&self, id: &str) -> CoreResult<()> {
        let path = self.path_for(id)?;
        if !path.is_file() {
            return Err(project_missing());
        }
        std::fs::remove_file(&path).map_err(CoreError::io)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectSummary {
    id: String,
    name: String,
    version: String,
    updated_at: u64,
}

fn project_missing() -> CoreError {
    CoreError::new("project_missing", "工程不存在", false)
}

// ---------------------------------------------------------------------------
// Packaging
// ---------------------------------------------------------------------------

/// Builds the standard repository ZIP for one project.
///
/// The README becomes `README.md`, the source document is sealed into
/// `sources.lzp` by the shared package layer, and every asset is read from its
/// local file or HTTPS URL and written under its declared `assets/...` path.
pub(crate) fn package_project(
    document: &ProjectDocument,
    source_ids: &[String],
    fetcher: &dyn AssetFetcher,
) -> CoreResult<Vec<u8>> {
    // Packaging is where the archive is written, so any asset that still exists
    // only as a URL is downloaded and declared here too, matching a save.
    let mut document = document.clone();
    document.resolve_portable_assets(fetcher)?;
    document.normalize()?;
    let document = &document;
    let sources = select_sources(&document.sources_json, source_ids)?;
    let readme = document.readme_bytes()?;
    let metadata = with_project_paths(&document.metadata)?;
    let mut assets: Vec<MarketAsset> = Vec::with_capacity(document.assets.len());
    for asset in &document.assets {
        let bytes = read_project_asset(asset, fetcher)?;
        assets.push(MarketAsset {
            path: asset.path.clone(),
            bytes,
        });
    }
    lzpmarket_package::build_market_package(&metadata, sources.as_bytes(), &readme, &assets)
}

/// Reads one project asset: exactly one of `bytesBase64`/`file`/`url` is set.
/// Embedded bytes are returned as they are; a file is read from disk and a URL
/// through the injected fetcher.
fn read_project_asset(asset: &ProjectAsset, fetcher: &dyn AssetFetcher) -> CoreResult<Vec<u8>> {
    let embedded = asset.bytes_base64.trim();
    let file = asset.file.trim();
    let url = asset.url.trim();
    let sources = [!embedded.is_empty(), !file.is_empty(), !url.is_empty()]
        .iter()
        .filter(|set| **set)
        .count();
    if sources > 1 {
        return Err(CoreError::invalid("工程图片只能配置内容、文件或链接之一"));
    }
    match (embedded.is_empty(), file.is_empty(), url.is_empty()) {
        (false, _, _) => project_assets::decode(embedded, MAX_LOCAL_ASSET_BYTES),
        (true, false, true) => {
            let path = Path::new(file);
            if !path.is_absolute() {
                return Err(CoreError::invalid("工程图片必须是绝对路径或 HTTPS 链接"));
            }
            read_bounded(path, MAX_LOCAL_ASSET_BYTES, "工程图片超过容量上限")
        }
        (true, true, false) => {
            if !url.starts_with("https://") {
                return Err(CoreError::invalid("工程图片链接必须是 HTTPS"));
            }
            let bytes = fetcher.fetch(url, MAX_LOCAL_ASSET_BYTES)?;
            if bytes.is_empty() {
                return Err(CoreError::invalid("工程图片链接返回了空内容"));
            }
            Ok(bytes)
        }
        (true, true, true) => Err(CoreError::invalid("工程图片缺少内容、文件或链接")),
        _ => Err(CoreError::invalid("工程图片只能配置内容、文件或链接之一")),
    }
}

/// Pins the metadata path keys to what the archive actually writes, so a
/// project never publishes a document that disagrees with its own archive.
fn with_project_paths(metadata: &Value) -> CoreResult<Value> {
    let mut object = metadata
        .as_object()
        .ok_or_else(|| CoreError::invalid("仓库元数据必须是 JSON 对象"))?
        .clone();
    object.insert(
        "readme".to_owned(),
        Value::String(lzpmarket_package::README_FILE.to_owned()),
    );
    object.insert(
        "sources".to_owned(),
        Value::String(lzpmarket_package::SOURCES_FILE.to_owned()),
    );
    Ok(Value::Object(object))
}

/// Keeps only the selected sources and source paths, in the document's own
/// order. An empty selection keeps the document whole.
///
/// One selection entry is either a top-level `sourceId`, or a
/// `sourceId::memberId` path into that source's own directory tree. Selecting a
/// member keeps the member, every descendant of it, and the folder ancestors it
/// needs, while every retained node keeps its original `id`/`parent`/password
/// and categories. Several entries take the union, an unknown entry is
/// rejected, and no filesystem path is ever involved.
pub(crate) fn select_sources(sources_json: &str, source_ids: &[String]) -> CoreResult<String> {
    if source_ids.is_empty() {
        validate_source_document(sources_json)?;
        return Ok(sources_json.to_owned());
    }
    let mut value: Value =
        serde_json::from_str(sources_json).map_err(|_| CoreError::parse("源文档不是合法 JSON"))?;
    retain_selected_sources(&mut value, source_ids)?;
    let text = serde_json::to_string(&value)
        .map_err(|_| CoreError::new("internal_error", "源文档序列化失败", false))?;
    validate_source_document(&text)?;
    Ok(text)
}

/// Counts the top-level sources a package publishes. This is the number of
/// result roots, which is not the number of selected paths: several
/// `sourceId::memberId` entries under one source still publish one root.
pub(crate) fn selected_source_count(
    sources_json: &str,
    source_ids: &[String],
) -> CoreResult<usize> {
    if source_ids.is_empty() {
        validate_source_document(sources_json)?;
        let value: Value = serde_json::from_str(sources_json)
            .map_err(|_| CoreError::parse("源文档不是合法 JSON"))?;
        return Ok(value
            .get("sources")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0));
    }
    let mut value: Value =
        serde_json::from_str(sources_json).map_err(|_| CoreError::parse("源文档不是合法 JSON"))?;
    retain_selected_sources(&mut value, source_ids)
}

/// Applies one selection to a source document in place and reports how many
/// top-level sources survive. Shared by [`select_sources`] and
/// [`selected_source_count`], so a package and its reported count can never
/// disagree.
fn retain_selected_sources(value: &mut Value, selections: &[String]) -> CoreResult<usize> {
    let sources = value
        .get_mut("sources")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| CoreError::parse("源文档缺少 sources 数组"))?;

    // A published root id or member id may contain any non-empty text up to 256
    // characters, including `::`, so the split is resolved against the ids that
    // actually exist: a whole entry that equals a root id wins outright, and
    // otherwise the longest root id used as a `rootId::` prefix names the root
    // and the remaining text is the member id, taken whole and never split
    // again.
    let root_ids: Vec<String> = sources
        .iter()
        .filter_map(|source| source.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut wanted: Vec<(usize, Option<String>)> = Vec::with_capacity(selections.len());
    for raw in selections {
        let entry = raw.trim();
        if entry.is_empty() {
            return Err(CoreError::invalid("选择的源路径不能为空"));
        }
        if let Some(index) = root_ids.iter().position(|id| id == entry) {
            wanted.push((index, None));
            continue;
        }
        let matched = root_ids
            .iter()
            .enumerate()
            .filter(|(_, id)| entry.starts_with(&format!("{id}::")))
            .max_by_key(|(_, id)| id.len());
        let Some((index, root_id)) = matched else {
            return Err(CoreError::invalid("选择的源路径包含不存在项目或目录"));
        };
        let member_id = entry[root_id.len() + 2..].to_owned();
        if member_id.is_empty() {
            return Err(CoreError::invalid("选择的源路径无效"));
        }
        wanted.push((index, Some(member_id)));
    }

    let mut whole: HashSet<usize> = HashSet::new();
    let mut partial: HashMap<usize, HashSet<String>> = HashMap::new();
    for (index, member_id) in wanted {
        match member_id {
            None => {
                whole.insert(index);
            }
            Some(member_id) => {
                partial.entry(index).or_default().insert(member_id);
            }
        }
    }

    let mut output: Vec<Value> = Vec::with_capacity(sources.len());
    let mut kept = 0usize;
    for (index, mut source) in sources.drain(..).enumerate() {
        if whole.contains(&index) {
            output.push(source);
            kept += 1;
            continue;
        }
        let Some(selected) = partial.get(&index) else {
            continue;
        };
        select_source_members(&mut source, selected)?;
        output.push(source);
        kept += 1;
    }
    *sources = output;
    Ok(kept)
}

/// Keeps one source's selected members plus their descendants and the folder
/// ancestors they need, in the source's own member order.
fn select_source_members(source: &mut Value, selected: &HashSet<String>) -> CoreResult<()> {
    let members = source
        .get_mut("members")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| CoreError::invalid("选择的源路径不包含任何目录或项目"))?;
    let ids: Vec<String> = members
        .iter()
        .map(|member| {
            member
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let parents: Vec<String> = members
        .iter()
        .map(|member| {
            member
                .get("parent")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let index: HashMap<&str, usize> = ids
        .iter()
        .enumerate()
        .map(|(slot, id)| (id.as_str(), slot))
        .collect();
    for id in selected {
        if !index.contains_key(id.as_str()) {
            return Err(CoreError::invalid("选择的源路径不包含任何目录或项目"));
        }
    }

    let mut keep: HashSet<&str> = HashSet::new();
    // Every selected node and the folder ancestors it needs.
    for id in selected {
        let mut cursor = id.as_str();
        while let Some(&slot) = index.get(cursor) {
            if !keep.insert(ids[slot].as_str()) {
                break;
            }
            let parent = parents[slot].as_str();
            if parent.is_empty() {
                break;
            }
            cursor = parent;
        }
    }
    // Every descendant of a selected node.
    for slot in 0..members.len() {
        let mut cursor = parents[slot].as_str();
        while let Some(&parent_slot) = index.get(cursor) {
            if selected.contains(ids[parent_slot].as_str()) {
                keep.insert(ids[slot].as_str());
                break;
            }
            cursor = parents[parent_slot].as_str();
        }
    }
    members.retain(|member| {
        member
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| keep.contains(id))
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

/// A project id is its file stem, so it must stay a plain safe name.
fn validate_project_id(id: &str) -> CoreResult<()> {
    let id = id.trim();
    if id.is_empty()
        || id.chars().count() > MAX_ID_CHARS
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        || id == "."
        || id == ".."
    {
        return Err(CoreError::invalid(
            "工程 ID 只能包含字母、数字、下划线、短横线或点",
        ));
    }
    Ok(())
}

/// Validates one metadata body through the single [`RepositoryMetadata`] model,
/// then pins the repository name so a project and its published document agree.
fn validate_metadata(metadata: &Value, name: &str) -> CoreResult<Value> {
    let bytes =
        serde_json::to_vec(metadata).map_err(|_| CoreError::invalid("仓库元数据无法序列化"))?;
    // `parse` owns the field contract; a `RepositoryTarget` is only the carrier
    // for the publisher/owner fallback, so a local project supplies the declared
    // publisher when it has one and an empty owner otherwise.
    let owner = metadata
        .get("publisher")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let target = RepositoryTarget {
        owner,
        repo: name.to_owned(),
        canonical: String::new(),
        raw_root: String::new(),
        owner_avatar: String::new(),
    };
    let parsed = RepositoryMetadata::parse(&bytes, &target)?;
    if !parsed.name.is_empty() && parsed.name != name {
        return Err(CoreError::invalid("工程仓库名称与元数据 name 不一致"));
    }
    serde_json::to_value(parsed)
        .map_err(|_| CoreError::new("internal_error", "仓库元数据序列化失败", false))
}

/// Validates one plaintext `v: 2` source document through the registry's own
/// strict reader, so a project, a published repository and an imported rules
/// file can never disagree about which documents are legal. This module only
/// enforces the shared 8 MiB protocol ceiling before handing the bytes over.
fn validate_source_document(plaintext: &str) -> CoreResult<()> {
    if plaintext.len() > protocol::MAX_SOURCE_BYTES {
        return Err(CoreError::new(
            "lzp_source_too_large",
            "源文档超过 8 MiB 上限",
            false,
        ));
    }
    crate::library::validate_market_source_bytes(plaintext.as_bytes())
}

/// Validates and normalizes the asset list: unique `assets/...` paths, each
/// carrying exactly one of embedded content, a local file or an HTTPS URL.
fn normalize_assets(assets: &[ProjectAsset]) -> CoreResult<Vec<ProjectAsset>> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut normalized: Vec<ProjectAsset> = Vec::with_capacity(assets.len());
    for asset in assets {
        let path = asset.path.trim();
        if !path.starts_with(lzpmarket_package::ASSETS_PREFIX)
            || path.ends_with('/')
            || path.contains('\\')
            || path.contains(':')
            || path.contains("..")
        {
            return Err(CoreError::invalid("工程图片路径必须是安全的 assets/ 路径"));
        }
        if !seen.insert(path) {
            return Err(CoreError::invalid("工程包含重复的图片路径"));
        }
        let file = asset.file.trim();
        let url = asset.url.trim();
        let embedded = asset.bytes_base64.trim();
        let sources = [!embedded.is_empty(), !file.is_empty(), !url.is_empty()]
            .iter()
            .filter(|set| **set)
            .count();
        if sources == 0 {
            return Err(CoreError::invalid("工程图片缺少内容、文件或链接"));
        }
        if sources > 1 {
            return Err(CoreError::invalid("工程图片只能配置内容、文件或链接之一"));
        }
        if !file.is_empty() && !Path::new(file).is_absolute() {
            return Err(CoreError::invalid("工程图片必须是绝对路径或 HTTPS 链接"));
        }
        if !url.is_empty() && !url.starts_with("https://") {
            return Err(CoreError::invalid("工程图片链接必须是 HTTPS"));
        }
        if !embedded.is_empty() {
            // Decode once so a malformed or oversized body is refused at the
            // document boundary rather than at package time.
            project_assets::decode(embedded, MAX_LOCAL_ASSET_BYTES)?;
        }
        normalized.push(ProjectAsset {
            path: path.to_owned(),
            file: file.to_owned(),
            url: url.to_owned(),
            bytes_base64: embedded.to_owned(),
        });
    }
    Ok(normalized)
}

fn to_json(value: impl Serialize) -> CoreResult<Value> {
    serde_json::to_value(value)
        .map_err(|_| CoreError::new("internal_error", "工程序列化失败", false))
}

fn serialize_pretty(value: &impl Serialize) -> CoreResult<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|_| CoreError::new("internal_error", "工程序列化失败", false))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn read_bounded(path: &Path, limit: usize, message: &str) -> CoreResult<Vec<u8>> {
    let metadata = std::fs::metadata(path).map_err(CoreError::io)?;
    if metadata.len() as usize > limit {
        return Err(CoreError::new("file_too_large", message, false));
    }
    std::fs::read(path).map_err(CoreError::io)
}

fn write_file(path: &Path, bytes: &[u8]) -> CoreResult<()> {
    let path = validate_absolute_path(path, "目的地")?;
    atomic_write(&path, bytes, false)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct NoNetwork;

    impl AssetFetcher for NoNetwork {
        fn fetch(&self, _url: &str, _limit: usize) -> CoreResult<Vec<u8>> {
            panic!("本用例不应访问网络")
        }
    }

    struct FixedAsset(&'static [u8]);

    impl AssetFetcher for FixedAsset {
        fn fetch(&self, _url: &str, _limit: usize) -> CoreResult<Vec<u8>> {
            Ok(self.0.to_vec())
        }
    }

    // The registry's strict v2 reader rejects a composite without real remote
    // members, so the fixture uses the simplest legal shape: two `kind: 0`
    // remote sources whose `id` is their normalized share address.
    const SOURCE: &str = r#"{"version":2,"sources":[{"v":2,"id":"https://www.lanzoux.com/s/demo","kind":0,"title":"工具","url":"https://www.lanzoux.com/s/demo","categories":["蓝奏云源"]},{"v":2,"id":"https://www.lanzoux.com/s/other","kind":0,"title":"","url":"https://www.lanzoux.com/s/other"}]}"#;

    fn metadata() -> Value {
        json!({
            "schema": 1,
            "name": "lzpmarket-demo",
            "version": "1.0.0",
            "versionMode": "semantic",
            "publisher": "LanzouPlus",
        })
    }

    fn document(id: &str) -> ProjectDocument {
        ProjectDocument::from_value(
            id,
            json!({
                "schema": 1,
                "id": id,
                "name": "lzpmarket-demo",
                "metadata": metadata(),
                "sourcesJson": SOURCE,
                "readme": "# Demo\n",
                "assets": [],
            }),
        )
        .expect("工程文档")
    }

    fn storage(tmp: &tempfile::TempDir) -> String {
        tmp.path().to_string_lossy().into_owned()
    }

    #[test]
    fn test_project_round_trips_through_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectStore::open(&storage(&tmp)).expect("store");
        let saved = store.save(document("demo")).expect("save");
        assert!(saved.created_at > 0);
        let loaded = store.load("demo").expect("load");
        assert_eq!(loaded.id, "demo");
        assert_eq!(loaded.sources_json, SOURCE);
        assert_eq!(loaded.metadata["name"], "lzpmarket-demo");
        assert_eq!(loaded.readme, "# Demo\n");
    }

    #[test]
    fn test_plain_export_is_not_encrypted_and_imports_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = storage(&tmp);
        ProjectStore::open(&root)
            .unwrap()
            .save(document("demo"))
            .unwrap();

        let destination = tmp.path().join("export.json");
        let result = execute(
            LzpMarketProjectsAction::ExportPlain {
                storage_root: root.clone(),
                id: "demo".to_owned(),
                destination: destination.to_string_lossy().into_owned(),
            },
            &NoNetwork,
            None,
        )
        .expect("export");
        assert_eq!(result["encrypted"], false);
        let bytes = std::fs::read(&destination).expect("file");
        // A project export is a plaintext JSON document, never an LZP1 blob.
        let value: Value = serde_json::from_slice(&bytes).expect("plain json");
        assert_eq!(value["id"], "demo");
        assert_eq!(value["sourcesJson"], SOURCE);

        let imported = execute(
            LzpMarketProjectsAction::ImportPlain {
                storage_root: root,
                path: destination.to_string_lossy().into_owned(),
                id: Some("imported".to_owned()),
            },
            &NoNetwork,
            None,
        )
        .expect("import");
        // An explicit import id wins over the id inside the exported document.
        assert_eq!(imported["id"], "imported");
        assert_eq!(imported["sourcesJson"], SOURCE);
    }

    #[test]
    fn test_list_reports_and_delete_removes_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = storage(&tmp);
        let store = ProjectStore::open(&root).unwrap();
        store.save(document("first")).unwrap();
        store.save(document("second")).unwrap();
        let listed = ProjectStore::open(&root).unwrap().list().unwrap();
        let ids: Vec<String> = listed["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert!(ids.contains(&"first".to_owned()));
        assert!(ids.contains(&"second".to_owned()));

        execute(
            LzpMarketProjectsAction::Delete {
                storage_root: root.clone(),
                id: "first".to_owned(),
            },
            &NoNetwork,
            None,
        )
        .expect("delete");
        let after = ProjectStore::open(&root).unwrap().list().unwrap();
        assert_eq!(after["projects"].as_array().unwrap().len(), 1);
        assert!(ProjectStore::open(&root).unwrap().load("first").is_err());
    }

    #[test]
    fn test_package_seals_the_source_and_reads_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = storage(&tmp);
        ProjectStore::open(&root)
            .unwrap()
            .save(document("demo"))
            .unwrap();
        let destination = tmp.path().join("repo.zip");
        let result = execute(
            LzpMarketProjectsAction::Package {
                storage_root: root.clone(),
                id: "demo".to_owned(),
                destination: destination.to_string_lossy().into_owned(),
                source_ids: Vec::new(),
            },
            &NoNetwork,
            None,
        )
        .expect("package");
        assert_eq!(result["sourceCount"], 2);

        let archive = std::fs::read(&destination).expect("archive");
        let parts = lzpmarket_package::read_market_package(&archive).expect("read package");
        assert_eq!(parts.sources, SOURCE.as_bytes());
        assert_eq!(parts.readme, b"# Demo\n");
        assert_eq!(parts.metadata["sources"], lzpmarket_package::SOURCES_FILE);
        assert_eq!(parts.metadata["readme"], lzpmarket_package::README_FILE);

        // And the archive imports back into an editable project.
        let imported = execute(
            LzpMarketProjectsAction::ImportPackage {
                storage_root: root,
                path: destination.to_string_lossy().into_owned(),
                id: Some("fromrepo".to_owned()),
            },
            &NoNetwork,
            None,
        )
        .expect("import package");
        // An explicit id wins over the repository-name fallback.
        assert_eq!(imported["id"], "fromrepo");
        assert_eq!(imported["name"], "lzpmarket-demo");
        assert_eq!(imported["sourcesJson"], SOURCE);
    }

    #[test]
    fn test_package_keeps_only_the_selected_sources() {
        let other = "https://www.lanzoux.com/s/other".to_owned();
        let selected = select_sources(SOURCE, std::slice::from_ref(&other)).expect("select");
        let value: Value = serde_json::from_str(&selected).unwrap();
        assert_eq!(value["sources"].as_array().unwrap().len(), 1);
        assert_eq!(value["sources"][0]["id"], other.as_str());
        // An empty selection keeps the document whole, an unknown id fails.
        assert_eq!(select_sources(SOURCE, &[]).unwrap(), SOURCE);
        assert!(select_sources(SOURCE, &["missing".to_owned()]).is_err());
        assert_eq!(
            selected_source_count(SOURCE, std::slice::from_ref(&other)).unwrap(),
            1
        );
        assert_eq!(selected_source_count(SOURCE, &[]).unwrap(), 2);
    }

    /// One composite whose folder tree is `nested/one`, with a sibling `two` at
    /// the composite root and a separate remote source next to it.
    const NESTED_SOURCE: &str = r#"{"version":2,"sources":[{"v":2,"id":"https://www.lanzoux.com/s/top","kind":0,"title":"Top","url":"https://www.lanzoux.com/s/top"},{"v":2,"id":"local:tree","kind":1,"title":"Tree","members":[{"kind":3,"id":"nested","title":"Nested"},{"kind":1,"id":"one","parent":"nested","url":"https://www.lanzoux.com/ione","password":"secret-one","title":"One","categories":["辅助"]},{"kind":1,"id":"two","url":"https://www.lanzoux.com/itwo","title":"Two"}]}]}"#;

    #[test]
    fn test_selecting_a_member_path_keeps_descendants_and_needed_ancestors() {
        let selected =
            select_sources(NESTED_SOURCE, &["local:tree::nested".to_owned()]).expect("select");
        let value: Value = serde_json::from_str(&selected).unwrap();
        assert_eq!(value["sources"].as_array().unwrap().len(), 1);
        let members = value["sources"][0]["members"].as_array().unwrap();
        let ids: Vec<&str> = members
            .iter()
            .map(|member| member["id"].as_str().unwrap())
            .collect();
        // The folder and its child survive; the sibling file does not.
        assert_eq!(ids, vec!["nested", "one"]);
        // The kept nodes keep their original parent, password and categories.
        assert_eq!(members[1]["parent"], "nested");
        assert_eq!(members[1]["password"], "secret-one");
        assert_eq!(members[1]["categories"][0], "辅助");
        // One root survives no matter how the path was written.
        assert_eq!(
            selected_source_count(NESTED_SOURCE, &["local:tree::nested".to_owned()]).unwrap(),
            1
        );

        // A union of a member path and a whole top-level source keeps both
        // roots, in document order, and never duplicates a shared root.
        let union = select_sources(
            NESTED_SOURCE,
            &[
                "local:tree::nested".to_owned(),
                "https://www.lanzoux.com/s/top".to_owned(),
            ],
        )
        .expect("union");
        let union: Value = serde_json::from_str(&union).unwrap();
        assert_eq!(union["sources"].as_array().unwrap().len(), 2);
        let union_ids: Vec<&str> = union["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|source| source["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            union_ids,
            vec!["https://www.lanzoux.com/s/top", "local:tree"]
        );

        // Selecting the whole composite and one of its members is one root.
        assert_eq!(
            selected_source_count(
                NESTED_SOURCE,
                &["local:tree".to_owned(), "local:tree::two".to_owned()],
            )
            .unwrap(),
            1
        );

        // Unknown roots and unknown members are refused, and a sibling file is
        // never dragged in by a member selection.
        assert!(select_sources(NESTED_SOURCE, &["local:tree::missing".to_owned()]).is_err());
        assert!(select_sources(NESTED_SOURCE, &["local:nope".to_owned()]).is_err());
        assert!(select_sources(NESTED_SOURCE, &["::nested".to_owned()]).is_err());
        assert!(select_sources(NESTED_SOURCE, &["local:tree::a::b".to_owned()]).is_err());
    }

    #[test]
    fn test_assets_come_from_a_local_file_or_a_url() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("icon.webp");
        std::fs::write(&local, b"local-bytes").unwrap();
        let mut project = document("demo");
        project.assets = vec![
            ProjectAsset {
                path: "assets/icon.webp".to_owned(),
                file: local.to_string_lossy().into_owned(),
                url: String::new(),
                bytes_base64: String::new(),
            },
            ProjectAsset {
                path: "assets/avatar.webp".to_owned(),
                file: String::new(),
                url: "https://cdn.example/avatar.webp".to_owned(),
                bytes_base64: String::new(),
            },
        ];
        let archive =
            package_project(&project, &[], &FixedAsset(b"remote-bytes")).expect("package");
        let parts = lzpmarket_package::read_market_package(&archive).expect("read");
        let mut assets: Vec<(String, Vec<u8>)> = parts
            .assets
            .into_iter()
            .map(|asset| (asset.path, asset.bytes))
            .collect();
        assets.sort();
        assert_eq!(
            assets,
            vec![
                ("assets/avatar.webp".to_owned(), b"remote-bytes".to_vec()),
                ("assets/icon.webp".to_owned(), b"local-bytes".to_vec()),
            ]
        );
    }

    #[test]
    fn test_blank_readme_with_an_image_becomes_a_markdown_file() {
        let mut project = document("demo");
        project.readme = String::new();
        project.assets = vec![ProjectAsset {
            path: "assets/cover.webp".to_owned(),
            file: "/sdcard/cover.webp".to_owned(),
            url: String::new(),
            bytes_base64: String::new(),
        }];
        project.readme_image = "assets/cover.webp".to_owned();
        let readme = project.readme_bytes().expect("readme");
        let text = String::from_utf8(readme).unwrap();
        assert!(text.contains("![cover.webp](assets/cover.webp)"));

        // Without text or an image there is nothing to publish.
        let mut bare = document("demo");
        bare.readme = String::new();
        bare.readme_image = String::new();
        assert!(bare.readme_bytes().is_err());
    }

    #[test]
    fn test_invalid_documents_are_rejected() {
        let cases = [
            ("bad/id", json!({"sourcesJson": SOURCE})),
            ("ok", json!({"sourcesJson": "not json"})),
            (
                "ok",
                json!({"sourcesJson": r#"{"version":1,"sources":[]}"#}),
            ),
            (
                "ok",
                json!({"sourcesJson": r#"{"version":2,"sources":[{"v":1}]}"#}),
            ),
            (
                "ok",
                json!({"sourcesJson": r#"{"version":2,"sources":[{"v":2,"id":"a","kind":1,"categories":[7]}]}"#}),
            ),
        ];
        for (id, body) in cases {
            let mut value = body;
            value["name"] = Value::String("lzpmarket-demo".to_owned());
            value["metadata"] = metadata();
            assert!(
                ProjectDocument::from_value(id, value).is_err(),
                "{id} should be rejected"
            );
        }
        // An empty title is legal and preserved verbatim.
        let document = ProjectDocument::from_value(
            "demo",
            json!({
                "name": "lzpmarket-demo",
                "metadata": metadata(),
                "sourcesJson": r#"{"version":2,"sources":[{"v":2,"id":"https://www.lanzoux.com/s/a","kind":0,"title":"","url":"https://www.lanzoux.com/s/a"}]}"#,
            }),
        )
        .expect("empty title");
        assert!(document.sources_json.contains("\"title\":\"\""));
    }

    #[test]
    fn test_metadata_is_validated_through_the_shared_model() {
        // A missing `versionMode` fails the shared parser rather than being
        // silently accepted, so a project cannot publish an unreadable repo.
        let mut broken = metadata();
        broken.as_object_mut().unwrap().remove("versionMode");
        assert!(ProjectDocument::from_value(
            "demo",
            json!({
                "name": "lzpmarket-demo",
                "metadata": broken,
                "sourcesJson": SOURCE,
            }),
        )
        .is_err());
        // `title` defaults to `name` exactly as the client model does.
        let document = document("demo");
        assert_eq!(document.metadata["title"], "lzpmarket-demo");
        assert_eq!(document.metadata["publisher"], "LanzouPlus");
    }

    #[test]
    fn test_asset_sources_are_exclusive_and_local_paths_absolute() {
        for assets in [
            vec![ProjectAsset {
                path: "assets/a.webp".to_owned(),
                file: "/tmp/a.webp".to_owned(),
                url: "https://cdn.example/a.webp".to_owned(),
                bytes_base64: String::new(),
            }],
            vec![ProjectAsset {
                path: "assets/a.webp".to_owned(),
                file: "relative/a.webp".to_owned(),
                url: String::new(),
                bytes_base64: String::new(),
            }],
            vec![ProjectAsset {
                path: "assets/a.webp".to_owned(),
                file: String::new(),
                url: "http://cdn.example/a.webp".to_owned(),
                bytes_base64: String::new(),
            }],
            vec![
                ProjectAsset {
                    path: "assets/a.webp".to_owned(),
                    file: "/tmp/a.webp".to_owned(),
                    url: String::new(),
                    bytes_base64: String::new(),
                },
                ProjectAsset {
                    path: "assets/a.webp".to_owned(),
                    file: "/tmp/b.webp".to_owned(),
                    url: String::new(),
                    bytes_base64: String::new(),
                },
            ],
            // Embedded content plus a URL is a second source on the same asset.
            vec![ProjectAsset {
                path: "assets/a.webp".to_owned(),
                file: String::new(),
                url: "https://cdn.example/a.webp".to_owned(),
                bytes_base64: PNG_BASE64.to_owned(),
            }],
        ] {
            let mut project = document("demo");
            project.assets = assets;
            assert!(
                ProjectDocument::from_value("demo", serde_json::to_value(&project).unwrap())
                    .is_err()
            );
        }

        // A record with no source at all is refused before it is ever stored.
        let mut bare = document("demo");
        bare.assets = vec![ProjectAsset {
            path: "assets/a.webp".to_owned(),
            file: String::new(),
            url: String::new(),
            bytes_base64: String::new(),
        }];
        assert!(ProjectDocument::from_value("demo", serde_json::to_value(&bare).unwrap()).is_err());
    }

    /// A real 2x2 RGBA PNG. Base64 of these exact bytes is the portable asset
    /// content the round-trip test moves between two storage roots.
    const PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xB6, 0x0D, 0x24, 0x00, 0x00, 0x00, 0x11, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x38,
        0xA1, 0x61, 0xF3, 0x1F, 0x84, 0x19, 0x60, 0x0C, 0x00, 0x4C, 0xAC, 0x08, 0xAD, 0x26, 0x1D,
        0x18, 0x93, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    const PNG_BASE64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEUlEQVR42mM4oWHzH4QZYAwATKwIrSYdGJMAAAAASUVORK5CYII=";

    fn real_png_asset(path: &str, file: &str) -> ProjectAsset {
        ProjectAsset {
            path: path.to_owned(),
            file: file.to_owned(),
            url: String::new(),
            bytes_base64: String::new(),
        }
    }

    #[test]
    fn test_real_png_survives_a_portable_export_and_import() {
        let source = tempfile::tempdir().unwrap();
        let source_root = storage(&source);
        let png_path = source.path().join("icon.png");
        std::fs::write(&png_path, PNG_BYTES).unwrap();

        let mut project = document("demo");
        project.assets = vec![real_png_asset(
            "assets/icon.png",
            &png_path.to_string_lossy(),
        )];
        ProjectStore::open(&source_root)
            .unwrap()
            .save(
                ProjectDocument::from_value("demo", serde_json::to_value(&project).unwrap())
                    .unwrap(),
            )
            .unwrap();

        // Export embeds the file bytes and exports plaintext only.
        let export = source.path().join("export.json");
        let result = execute(
            LzpMarketProjectsAction::ExportPlain {
                storage_root: source_root.clone(),
                id: "demo".to_owned(),
                destination: export.to_string_lossy().into_owned(),
            },
            &NoNetwork,
            None,
        )
        .expect("export");
        assert_eq!(result["encrypted"], false);
        let exported: Value = serde_json::from_slice(&std::fs::read(&export).unwrap()).unwrap();
        assert_eq!(
            exported["assets"][0]["bytesBase64"],
            Value::String(PNG_BASE64.to_owned())
        );
        assert_eq!(exported["assets"][0]["file"], Value::String(String::new()));

        // The original file is deleted before the project is imported elsewhere.
        std::fs::remove_file(&png_path).unwrap();
        let target = tempfile::tempdir().unwrap();
        execute(
            LzpMarketProjectsAction::ImportPlain {
                storage_root: storage(&target),
                path: export.to_string_lossy().into_owned(),
                id: Some("moved".to_owned()),
            },
            &NoNetwork,
            None,
        )
        .expect("import");

        // Packaging the moved project still publishes the identical PNG bytes.
        let archive = execute(
            LzpMarketProjectsAction::Package {
                storage_root: storage(&target),
                id: "moved".to_owned(),
                destination: target
                    .path()
                    .join("repo.zip")
                    .to_string_lossy()
                    .into_owned(),
                source_ids: Vec::new(),
            },
            &NoNetwork,
            None,
        )
        .expect("package");
        assert_eq!(archive["sourceCount"], 2);
        let parts = lzpmarket_package::read_market_package(
            &std::fs::read(target.path().join("repo.zip")).unwrap(),
        )
        .expect("read");
        assert_eq!(parts.assets.len(), 1);
        assert_eq!(parts.assets[0].bytes, PNG_BYTES);
    }

    #[test]
    fn test_metadata_icon_url_is_downloaded_into_the_assets_tree() {
        let mut project = document("demo");
        let mut metadata = metadata();
        metadata["icon"] = Value::String("https://cdn.example/icon.png".to_owned());
        project.metadata = metadata;

        let archive = package_project(&project, &[], &FixedAsset(PNG_BYTES)).expect("package");
        let parts = lzpmarket_package::read_market_package(&archive).expect("read");
        assert_eq!(parts.metadata["icon"], "assets/icon.png");
        assert_eq!(parts.assets.len(), 1);
        assert_eq!(parts.assets[0].path, "assets/icon.png");
        assert_eq!(parts.assets[0].bytes, PNG_BYTES);
    }

    #[test]
    fn test_save_embeds_url_and_readme_image_assets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = storage(&tmp);
        let mut project = document("demo");
        project.readme = String::new();
        project.metadata = {
            let mut m = metadata();
            m["icon"] = Value::String("https://cdn.example/icon.png".to_owned());
            m
        };
        project.readme_image = "https://cdn.example/cover.png".to_owned();
        let saved = execute(
            LzpMarketProjectsAction::Save {
                storage_root: root.clone(),
                id: "demo".to_owned(),
                document: serde_json::to_value(&project).unwrap(),
            },
            &FixedAsset(PNG_BYTES),
            None,
        )
        .expect("save");
        assert_eq!(saved["metadata"]["icon"], "assets/icon.png");
        assert_eq!(saved["readmeImage"], "assets/readme.png");
    }

    #[test]
    fn test_schema_must_be_one_when_present() {
        let mut value = serde_json::to_value(document("demo")).unwrap();
        value["schema"] = Value::Number(2.into());
        assert!(ProjectDocument::from_value("demo", value).is_err());

        let mut value = serde_json::to_value(document("demo")).unwrap();
        value.as_object_mut().unwrap().remove("schema");
        assert!(ProjectDocument::from_value("demo", value).is_ok());
    }

    #[test]
    fn test_import_package_defaults_to_the_repository_name_as_project_id() {
        // A 100-character repository name is legal on GitHub, so an archive
        // imported without an explicit id must be storable under that name.
        let long_name = "a".repeat(100);
        let mut parts = lzpmarket_package::read_market_package(
            &package_project(&document("demo"), &[], &NoNetwork).unwrap(),
        )
        .unwrap();
        parts.metadata["name"] = Value::String(long_name.clone());
        let imported = ProjectDocument::from_package("", parts).expect("long repository name");
        assert_eq!(imported.id, long_name);
        assert_eq!(imported.name, long_name);

        // One more character exceeds the aligned 100-character ceiling.
        let too_long = "a".repeat(101);
        let mut parts = lzpmarket_package::read_market_package(
            &package_project(&document("demo"), &[], &NoNetwork).unwrap(),
        )
        .unwrap();
        parts.metadata["name"] = Value::String(too_long);
        assert!(ProjectDocument::from_package("", parts).is_err());
    }
}
