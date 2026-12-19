//! LZPMarket GitHub repository subscriptions for the LanzouYOU core.
//!
//! A published repository is a public GitHub repo whose root carries
//! `lzpmarket.json` (schema 1 metadata), `sources.lzp` (the `LZP1` container
//! from [`crate::lzpmarket_protocol`]) and a README. GitHub owns the content;
//! this module only reads it and keeps a local snapshot.
//!
//! Every read goes to `https://raw.githubusercontent.com/<owner>/<repo>/HEAD/<path>`.
//! `HEAD` is a symbolic ref that GitHub resolves to the repository's default
//! branch, so a custom default branch works the same as `main` or `master` and
//! no `api.github.com` branch lookup (or rate limit) is involved. A `main` /
//! `master` fallback would silently mis-read a repository whose default branch
//! is neither, so it is never attempted.
//!
//! Two cache levels share one file per repository:
//!
//! * [`LzpMarketAction::Preview`] reads metadata only, so a market row never
//!   downloads or decodes `sources.lzp`;
//! * [`LzpMarketAction::Read`] additionally decodes and validates the source
//!   document and the README.
//! * [`LzpMarketAction::Readme`] reads metadata and the README for the detail
//!   view; it never downloads `sources.lzp` and never replaces an installed
//!   snapshot.
//!
//! README bodies are session state. They live for one client session keyed by
//! the storage root and the exact metadata identity they describe, are never
//! written to the disk snapshot, and are always reread in a new session or after
//! a metadata change. A forced read bypasses any intermediate HTTP cache with a
//! monotonic query and `Cache-Control: no-cache`.
//!
//! A preview never overwrites a complete snapshot. When the upstream version
//! moved, the freshly previewed metadata is kept beside the snapshot as a
//! pending-update marker (`upstreamAhead`) and the decoded sources and their
//! saved categories stay on disk until a later `Read` re-validates the whole
//! repository and replaces the snapshot. Repository `updatedAt` is never used
//! as a source version.
//!
//! Open-source implementations consulted (algorithm ideas only, no code copied):
//! the LanzouPlus Java `MarketRepositoryClient`/`MarketRepository` pair and the
//! `lanzouyou-market` service reader; this module follows their file contract.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{CoreError, CoreResult};
use crate::lzpmarket_protocol as protocol;

/// Published `lzpmarket.json` ceiling, matching the Java client and the server.
pub(crate) const METADATA_LIMIT: usize = 512 * 1024;
/// Published README ceiling.
pub(crate) const README_LIMIT: usize = 2 * 1024 * 1024;
/// One on-disk snapshot: plaintext sources, README, metadata plus headroom.
pub(crate) const CACHE_LIMIT: usize =
    2 * protocol::MAX_SOURCE_BYTES + README_LIMIT + METADATA_LIMIT + 1024 * 1024;
/// How long a snapshot is reused before the repository root is read again.
const CACHE_TTL_MS: u64 = 60 * 60 * 1000;
/// The only host repository content is read from.
const RAW_HOST: &str = "raw.githubusercontent.com";
/// Bound for the accepted repository link itself.
const MAX_URL_CHARS: usize = 2048;

/// Serializes cache reads and writes, so two actions never race one file.
static STORE_LOCK: Mutex<()> = Mutex::new(());
/// Monotonic suffix for a forced read, so an intermediate HTTP cache cannot
/// answer with an older body.
static REFRESH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// One process session. A new owner stands in for a restarted client.
const PROCESS_SESSION: &str = "process";

/// README bodies live for one client session, keyed by session owner, the
/// canonical storage root and the repository. Each entry remembers the exact
/// metadata identity it describes, so an installed older snapshot can never
/// supply a body for newer metadata.
static SESSION_READMES: Lazy<Mutex<HashMap<String, RepositorySnapshot>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Per-repository README locks, so two detail reads never fetch the same body.
static README_LOCKS: Lazy<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

pub(crate) fn readme_lock(key: &str) -> Arc<Mutex<()>> {
    use std::collections::hash_map::Entry;
    let mut locks = README_LOCKS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    match locks.entry(key.to_owned()) {
        Entry::Occupied(entry) => Arc::clone(entry.get()),
        Entry::Vacant(entry) => Arc::clone(entry.insert(Arc::new(Mutex::new(())))),
    }
}

// ---------------------------------------------------------------------------
// JSON FFI surface
// ---------------------------------------------------------------------------

/// One `op: "lzp_market"` request body.
#[derive(Clone, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum LzpMarketAction {
    /// Metadata-only snapshot: `lzpmarket.json` only, cached per repository.
    Preview {
        storage_root: String,
        url: String,
        /// Re-reads the metadata even inside the cache TTL; the manual
        /// "check for an update" path.
        #[serde(default)]
        force: bool,
    },
    /// Complete snapshot: metadata, decoded `sources.lzp` and the README.
    Read {
        storage_root: String,
        url: String,
        #[serde(default)]
        force: bool,
    },
    /// Detail view: metadata plus README only. `sources.lzp` is never read and
    /// an installed snapshot is never replaced.
    Readme {
        storage_root: String,
        url: String,
        #[serde(default)]
        force: bool,
    },
    /// Reads the cached snapshot state without touching the network.
    CacheState { storage_root: String, url: String },
    /// Subscribes the repository: a full read must succeed first, then the one
    /// `kind: 4` top-level container is registered in the local catalog.
    Add {
        storage_root: String,
        expected_generation: u64,
        url: String,
    },
    GithubInfo {
        storage_root: String,
        url: String,
        #[serde(default)]
        force: bool,
        #[cfg(test)]
        #[serde(default)]
        test_origin: Option<String>,
    },
    GithubStar {
        storage_root: String,
        url: String,
        github_session: crate::github_market_projects::GithubSession,
        #[serde(default)]
        starred: Option<bool>,
        #[cfg(test)]
        #[serde(default)]
        test_origin: Option<String>,
    },
}
#[cfg(test)]
impl LzpMarketAction {
    fn test_origin(&self) -> Option<&str> {
        match self {
            Self::GithubInfo { test_origin, .. } | Self::GithubStar { test_origin, .. } => {
                test_origin.as_deref()
            }
            _ => None,
        }
    }
}

/// Dispatches one LZPMarket repository action.
pub(crate) fn execute(action: LzpMarketAction) -> CoreResult<Value> {
    #[cfg(test)]
    let test_origin_owned = action.test_origin().map(str::to_owned);
    #[cfg(test)]
    let test_origin = test_origin_owned.as_deref();
    #[cfg(not(test))]
    let test_origin: Option<&str> = None;
    match action {
        LzpMarketAction::GithubInfo {
            storage_root,
            url,
            force,
            ..
        } => {
            let target = canonical_target(&url)?;
            let directory = validate_storage_root(&storage_root)?;
            crate::lzpmarket_github::repository_info(&directory, &target, force, test_origin)
        }
        LzpMarketAction::GithubStar {
            storage_root,
            url,
            github_session,
            starred,
            ..
        } => {
            let target = canonical_target(&url)?;
            let _directory = validate_storage_root(&storage_root)?;
            crate::lzpmarket_github::star_state(&target, &github_session, starred, test_origin)
        }
        LzpMarketAction::Preview {
            storage_root,
            url,
            force,
        } => {
            let target = canonical_target(&url)?;
            let store = MarketStore::open(&storage_root, Box::new(HttpTransport))?;
            Ok(store.preview(&target, force)?.preview_json())
        }
        LzpMarketAction::Read {
            storage_root,
            url,
            force,
        } => {
            let target = canonical_target(&url)?;
            let store = MarketStore::open(&storage_root, Box::new(HttpTransport))?;
            Ok(store.read(&target, force)?.read_json(&target)?)
        }
        LzpMarketAction::Readme {
            storage_root,
            url,
            force,
        } => {
            let target = canonical_target(&url)?;
            let store = MarketStore::open(&storage_root, Box::new(HttpTransport))?;
            Ok(store.readme(&target, force)?.readme_json(&target)?)
        }
        LzpMarketAction::CacheState { storage_root, url } => {
            let target = canonical_target(&url)?;
            let store = MarketStore::open(&storage_root, Box::new(HttpTransport))?;
            Ok(store.cache_state(&target))
        }
        LzpMarketAction::Add {
            storage_root,
            expected_generation,
            url,
        } => {
            let target = canonical_target(&url)?;
            let store = MarketStore::open(&storage_root, Box::new(HttpTransport))?;
            // The subscription registers only after the repository really
            // reads: metadata, LZP1 sources and README all validated.
            let snapshot = store.read(&target, false)?;
            if !snapshot.sources_loaded {
                return Err(CoreError::parse("仓库源文件尚未读取，无法订阅"));
            }
            crate::library::register_market_repository(
                &storage_root,
                expected_generation,
                &target.canonical,
                &snapshot.metadata,
            )
        }
    }
}

/// Reads the decoded plaintext of a repository's most recent complete snapshot
/// in `storage_root`, without touching the network.
///
/// The registry uses this to build the `kind: 4` container's interior pages
/// from the cached sources, so entering a subscription never re-downloads
/// `sources.lzp`. A metadata-only preview (or a missing cache) yields `None`
/// and the caller performs a full read first.
pub(crate) fn cached_repository_sources(
    storage_root: &str,
    url: &str,
) -> CoreResult<Option<Vec<u8>>> {
    let target = canonical_target(url)?;
    let directory = validate_storage_root(storage_root)?;
    let store = MarketStore {
        directory,
        transport: Box::new(UnusedTransport),
        session: PROCESS_SESSION.to_owned(),
    };
    // Same bounded cache read the store uses for its own actions, taken under
    // the same short lock so it never observes a half-written snapshot.
    let snapshot = {
        let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
        store.load(&target)?
    };
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    if !snapshot.sources_loaded || snapshot.source_json.is_empty() {
        return Ok(None);
    }
    Ok(Some(snapshot.source_json.into_bytes()))
}

pub(crate) fn export_seed_repository(storage_root: &str, url: &str) -> CoreResult<Value> {
    let target = canonical_target(url)?;
    let store = MarketStore::open(storage_root, Box::new(UnusedTransport))?;
    let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
    let snapshot = store
        .load(&target)?
        .filter(|snapshot| snapshot.sources_loaded && snapshot.github_url == target.canonical)
        .ok_or_else(|| {
            CoreError::new(
                "repository_cache_missing",
                "请先完整读取该 GitHub 仓库",
                true,
            )
        })?;
    crate::library::validate_market_source_bytes(snapshot.source_json.as_bytes())?;
    let source: Value = serde_json::from_str(&snapshot.source_json)
        .map_err(|_| CoreError::parse("仓库缓存不是 v2 源文档"))?;
    Ok(json!({"githubUrl":target.canonical,"metadata":snapshot.metadata,"sourceDocument":source}))
}

pub(crate) fn validate_seed_repository(
    url: &str,
    metadata: &Value,
    source: &Value,
) -> CoreResult<()> {
    let target = canonical_target(url)?;
    if target.canonical != url {
        return Err(CoreError::invalid("仓库链接不是规范地址"));
    }
    let object = metadata
        .as_object()
        .ok_or_else(|| CoreError::parse("仓库元数据无效"))?;
    const FIELDS: &[&str] = &[
        "schema",
        "name",
        "title",
        "version",
        "versionMode",
        "publisher",
        "publisherAvatar",
        "description",
        "icon",
        "readme",
        "sources",
        "categories",
    ];
    if object.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        return Err(CoreError::parse("仓库元数据包含未知字段"));
    }
    let metadata_bytes =
        serde_json::to_vec(metadata).map_err(|_| CoreError::parse("仓库元数据无效"))?;
    if metadata_bytes.len() > METADATA_LIMIT {
        return Err(CoreError::invalid("仓库元数据过大"));
    }
    RepositoryMetadata::parse(&metadata_bytes, &target)?;
    let source_bytes =
        serde_json::to_vec(source).map_err(|_| CoreError::parse("仓库源文档无效"))?;
    crate::library::validate_market_source_bytes(&source_bytes)
}

pub(crate) fn install_seed_repository(
    storage_root: &str,
    url: &str,
    metadata: &Value,
    source: &Value,
) -> CoreResult<()> {
    validate_seed_repository(url, metadata, source)?;
    let target = canonical_target(url)?;
    let store = MarketStore::open(storage_root, Box::new(UnusedTransport))?;
    let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
    if let Some(existing) = store.load(&target)? {
        if existing.github_url != target.canonical {
            return Err(CoreError::invalid("仓库缓存身份冲突"));
        }
        return Ok(());
    }
    let metadata = RepositoryMetadata::parse(
        &serde_json::to_vec(metadata).map_err(|_| CoreError::parse("仓库元数据无效"))?,
        &target,
    )?;
    let source_json =
        serde_json::to_string(source).map_err(|_| CoreError::parse("仓库源文档无效"))?;
    store.save(&RepositorySnapshot::from_parts(
        &target,
        metadata,
        source_json,
        String::new(),
        true,
        None,
        false,
    ))
}

// ---------------------------------------------------------------------------
// GitHub repository target
// ---------------------------------------------------------------------------

/// A validated `owner/repo` repository root on `github.com`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepositoryTarget {
    pub(crate) owner: String,
    pub(crate) repo: String,
    /// `https://github.com/<owner>/<repo>`: the only durable identity.
    pub(crate) canonical: String,
    /// `https://raw.githubusercontent.com/<owner>/<repo>/HEAD/`.
    pub(crate) raw_root: String,
    /// `https://github.com/<owner>.png?size=96`.
    pub(crate) owner_avatar: String,
}

impl RepositoryTarget {
    /// The one URL shape this module ever reads a repository file through.
    ///
    /// The relative path is pushed as URL path segments, so characters such as
    /// `#` or `?` that appear in a real file name are percent-encoded instead of
    /// turning into a fragment or a query.
    fn raw_url(&self, path: &str) -> CoreResult<String> {
        let relative = safe_relative_path(path)?;
        let base = format!("https://{RAW_HOST}/{}/{}/HEAD/", self.owner, self.repo);
        let mut url =
            reqwest::Url::parse(&base).map_err(|_| CoreError::invalid("仓库资源地址无效"))?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| CoreError::invalid("仓库资源地址无效"))?;
            segments.pop_if_empty();
            for part in relative.split('/') {
                segments.push(part);
            }
        }
        Ok(url.to_string())
    }
}

/// Parses one repository link. A manual read accepts any well-formed public
/// repository; only the market submission path applies the `lzpmarket-` prefix
/// rule, so a manually added repository without that prefix still reads.
pub(crate) fn canonical_target(raw: &str) -> CoreResult<RepositoryTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::invalid("请输入 GitHub 仓库的 HTTPS 链接"));
    }
    if trimmed.chars().count() > MAX_URL_CHARS {
        return Err(CoreError::invalid("GitHub 仓库链接过长"));
    }
    let parsed =
        reqwest::Url::parse(trimmed).map_err(|_| CoreError::invalid("GitHub 仓库链接无效"))?;
    if parsed.scheme() != "https"
        || parsed
            .host_str()
            .map(|host| host.eq_ignore_ascii_case("github.com"))
            != Some(true)
    {
        return Err(CoreError::invalid("请输入 GitHub 仓库的 HTTPS 链接"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err(CoreError::invalid("链接不能包含用户名、密码或端口"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(CoreError::invalid("链接必须指向 GitHub 仓库根目录"));
    }
    let mut path = parsed.path().trim_end_matches('/').to_owned();
    if let Some(stripped) = path.strip_suffix(".git") {
        path = stripped.to_owned();
    }
    // Exactly `/<owner>/<repo>`: a `/tree/<branch>` or `/blob/...` link names a
    // path inside the repository, not its root, so it is not a repository link.
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    if segments.len() != 2 {
        return Err(CoreError::invalid("链接必须指向 GitHub 仓库根目录"));
    }
    let (owner, repo) = (segments[0], segments[1]);
    if !valid_owner(owner) || !valid_repo(repo) {
        return Err(CoreError::invalid("链接必须指向 GitHub 仓库根目录"));
    }
    let canonical = format!("https://github.com/{owner}/{repo}");
    let raw_root = format!("https://{RAW_HOST}/{owner}/{repo}/HEAD/");
    let owner_avatar = format!("https://github.com/{owner}.png?size=96");
    Ok(RepositoryTarget {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        canonical,
        raw_root,
        owner_avatar,
    })
}

fn valid_owner(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !value.starts_with('-')
        && !value.ends_with('-')
}

fn valid_repo(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && !value.starts_with('.')
}

/// Bounds one repository-relative path. The only structural rule is that no
/// segment may climb out of the published root (`..`) and no segment may be
/// blank, matching the Java client, which forbids `..` path segments and
/// separator characters but allows any valid UTF-8 file name.
pub(crate) fn safe_relative_path(path: &str) -> CoreResult<String> {
    let path = path.trim();
    let invalid = || CoreError::invalid("仓库文件路径无效");
    if path.is_empty() || path.len() > 512 || path.starts_with('/') {
        return Err(invalid());
    }
    if path.contains('\\') || path.contains('\0') || path.contains(':') {
        return Err(invalid());
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return Err(invalid());
    }
    Ok(path.to_owned())
}

// ---------------------------------------------------------------------------
// lzpmarket.json metadata (schema 1)
// ---------------------------------------------------------------------------

/// The one repository metadata model, shared by the preview, the complete
/// snapshot and the on-disk cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RepositoryMetadata {
    pub(crate) schema: i64,
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) version: String,
    pub(crate) version_mode: String,
    pub(crate) publisher: String,
    pub(crate) publisher_avatar: String,
    #[serde(default)]
    pub(crate) description: String,
    pub(crate) icon: String,
    pub(crate) readme: String,
    pub(crate) sources: String,
    #[serde(default)]
    pub(crate) categories: Vec<String>,
}

impl RepositoryMetadata {
    /// Parses and validates one `lzpmarket.json` document against its target,
    /// so the publisher fallback and the `HEAD` root come from one place.
    pub(crate) fn parse(bytes: &[u8], target: &RepositoryTarget) -> CoreResult<Self> {
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|_| CoreError::parse("lzpmarket.json 不是合法 JSON"))?;
        let object = value
            .as_object()
            .ok_or_else(|| CoreError::parse("lzpmarket.json 不是合法 JSON"))?;
        match object.get("schema") {
            Some(Value::Number(number)) if number.as_i64() == Some(1) => {}
            Some(_) => return Err(CoreError::parse("只接受 schema 为 1 的仓库元数据")),
            None => return Err(CoreError::parse("lzpmarket.json 缺少字段 schema")),
        }
        let name = required_text(object, "name", "lzpmarket.json 缺少字段 name")?;
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        {
            return Err(CoreError::parse("仓库名称无效"));
        }
        let title = optional_text(object, "title")?.unwrap_or_else(|| name.clone());
        let version = required_text(object, "version", "lzpmarket.json 缺少字段 version")?;
        let version_mode =
            required_text(object, "versionMode", "lzpmarket.json 缺少字段 versionMode")?;
        // Reuse the shared comparison grammar, so a version that does not match
        // its declared mode is rejected identically here and on the Java client.
        protocol::compare_versions(&version_mode, &version, &version)?;
        // `title` and `publisher` are optional: an omitted publisher falls back
        // to the GitHub owner login, matching the documented contract.
        let publisher = match optional_text(object, "publisher")? {
            Some(value) if !value.is_empty() => value,
            _ => target.owner.clone(),
        };
        let publisher_avatar = image_field(object, "publisherAvatar")?;
        let icon = image_field(object, "icon")?;
        let description = optional_text(object, "description")?.unwrap_or_default();
        let readme = optional_relative_path(
            object,
            "readme",
            "README.md",
            "lzpmarket.json 的字段 readme 不可用",
        )?;
        let sources = optional_relative_path(
            object,
            "sources",
            "sources.lzp",
            "lzpmarket.json 的字段 sources 不可用",
        )?;
        let categories = metadata_categories(object)?;
        Ok(Self {
            schema: 1,
            name,
            title,
            version,
            version_mode,
            publisher,
            publisher_avatar,
            description,
            icon,
            readme,
            sources,
            categories,
        })
    }

    /// Resolves one image field against the repository root. A repository
    /// relative asset becomes a raw URL; an HTTPS URL is kept as-is.
    pub(crate) fn asset_url(&self, raw_root: &str, asset: &str) -> CoreResult<String> {
        if asset.is_empty() {
            return Ok(String::new());
        }
        if asset.starts_with("https://") {
            return Ok(asset.to_owned());
        }
        Ok(format!("{raw_root}{}", safe_relative_path(asset)?))
    }

    /// The display avatar: the metadata avatar when set, otherwise the GitHub
    /// owner avatar. The two fields never substitute for one another.
    pub(crate) fn resolved_avatar(&self, target: &RepositoryTarget) -> CoreResult<String> {
        if self.publisher_avatar.is_empty() {
            Ok(target.owner_avatar.clone())
        } else {
            self.asset_url(&target.raw_root, &self.publisher_avatar)
        }
    }
}

fn required_text(
    object: &serde_json::Map<String, Value>,
    key: &str,
    message: &str,
) -> CoreResult<String> {
    match object.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
        _ => Err(CoreError::parse(message.to_owned())),
    }
}

fn optional_text(object: &serde_json::Map<String, Value>, key: &str) -> CoreResult<Option<String>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim().to_owned())),
        Some(_) => Err(CoreError::parse(format!(
            "lzpmarket.json 的字段 {key} 不可用"
        ))),
    }
}

/// `icon` / `publisherAvatar`: a repository-relative path or an HTTPS URL.
fn image_field(object: &serde_json::Map<String, Value>, key: &str) -> CoreResult<String> {
    let message = || CoreError::parse(format!("字段 {key} 必须是仓库内相对路径或 HTTPS 链接"));
    let raw = match object.get(key) {
        None | Some(Value::Null) => return Ok(String::new()),
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(_) => return Err(message()),
    };
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.starts_with("https://") {
        let parsed = reqwest::Url::parse(&raw).map_err(|_| message())?;
        if parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(message());
        }
        return Ok(raw);
    }
    safe_relative_path(&raw).map_err(|_| message())
}

/// `readme` / `sources`: a bounded relative path with a documented default.
fn optional_relative_path(
    object: &serde_json::Map<String, Value>,
    key: &str,
    default: &str,
    message: &str,
) -> CoreResult<String> {
    let raw = match object.get(key) {
        None | Some(Value::Null) => return Ok(default.to_owned()),
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(_) => return Err(CoreError::parse(message.to_owned())),
    };
    if raw.is_empty() {
        return Ok(default.to_owned());
    }
    safe_relative_path(&raw).map_err(|_| CoreError::parse(message.to_owned()))
}

fn metadata_categories(object: &serde_json::Map<String, Value>) -> CoreResult<Vec<String>> {
    let items = match object.get("categories") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(CoreError::parse("lzpmarket.json 的字段 categories 不可用")),
    };
    let mut names: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let raw = item
            .as_str()
            .ok_or_else(|| CoreError::parse("lzpmarket.json 的字段 categories 不可用"))?;
        names.push(raw.to_owned());
    }
    Ok(protocol::normalize_categories(&names))
}

// ---------------------------------------------------------------------------
// Bounded repository reads
// ---------------------------------------------------------------------------

/// One bounded repository-root read. The production implementation is HTTPS
/// only and reached through a redirect-disabled client, so every hop would be
/// re-validated; the tests inject a fixture transport instead of the network.
pub(crate) trait Transport: Send + Sync {
    fn get(
        &self,
        url: &str,
        limit: usize,
        fresh: bool,
        validate: &dyn Fn(&[u8]) -> CoreResult<()>,
    ) -> CoreResult<Vec<u8>>;
}

struct HttpTransport;

pub(crate) fn repository_status_error(status: reqwest::StatusCode) -> CoreError {
    if status == reqwest::StatusCode::NOT_FOUND {
        repository_missing_error()
    } else {
        CoreError::remote(
            format!("仓库读取失败（HTTP {}）", status.as_u16()),
            status.is_server_error(),
        )
    }
}

pub(crate) fn repository_too_large_error() -> CoreError {
    CoreError::new("repository_file_too_large", "仓库文件超过容量上限", false)
}

fn repository_missing_error() -> CoreError {
    CoreError::new("repository_file_missing", "公开仓库缺少根文件", false)
}

fn repository_request_url(url: &str, fresh: bool) -> CoreResult<reqwest::Url> {
    let mut parsed =
        reqwest::Url::parse(url).map_err(|_| CoreError::invalid("仓库资源地址无效"))?;
    if parsed.scheme() != "https" || parsed.host_str() != Some(RAW_HOST) || parsed.query().is_some()
    {
        return Err(CoreError::invalid(
            "仓库资源必须来自 raw.githubusercontent.com",
        ));
    }
    if fresh {
        parsed.query_pairs_mut().append_pair(
            "lzp-refresh",
            &REFRESH_SEQUENCE.fetch_add(1, Ordering::Relaxed).to_string(),
        );
    }
    Ok(parsed)
}

impl Transport for HttpTransport {
    fn get(
        &self,
        url: &str,
        limit: usize,
        fresh: bool,
        validate: &dyn Fn(&[u8]) -> CoreResult<()>,
    ) -> CoreResult<Vec<u8>> {
        let url = repository_request_url(url, fresh)?;
        crate::github_public_transport::get(
            url.as_str(),
            limit,
            fresh,
            validate,
            repository_status_error,
            repository_too_large_error,
            Some(repository_missing_error),
        )
    }
}

// ---------------------------------------------------------------------------
// Snapshots and the on-disk cache
// ---------------------------------------------------------------------------

/// One cached repository snapshot. A metadata-only preview keeps empty sources;
/// a complete snapshot keeps the decoded plaintext so a later read reuses it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RepositorySnapshot {
    github_url: String,
    raw_root: String,
    owner_avatar: String,
    metadata: RepositoryMetadata,
    #[serde(default)]
    source_json: String,
    /// README is session state: never written to the disk snapshot.
    #[serde(skip)]
    readme: String,
    sources_loaded: bool,
    checked_at: u64,
    /// The previewed upstream metadata when a preview saw a version the full
    /// snapshot does not carry yet. The stored snapshot itself never moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_metadata: Option<RepositoryMetadata>,
    #[serde(default, skip_serializing_if = "is_false")]
    upstream_ahead: bool,
}

impl RepositorySnapshot {
    /// Same snapshot with this session's detail body attached; the cached
    /// checkpoint never moves just because a body was filled in.
    fn with_readme(mut self, readme: String) -> Self {
        self.readme = readme;
        self
    }

    fn from_parts(
        target: &RepositoryTarget,
        metadata: RepositoryMetadata,
        source_json: String,
        readme: String,
        sources_loaded: bool,
        pending_metadata: Option<RepositoryMetadata>,
        upstream_ahead: bool,
    ) -> Self {
        Self {
            github_url: target.canonical.clone(),
            raw_root: target.raw_root.clone(),
            owner_avatar: target.owner_avatar.clone(),
            metadata,
            source_json,
            readme,
            sources_loaded,
            checked_at: now_ms(),
            pending_metadata,
            upstream_ahead,
        }
    }

    fn preview_json(&self) -> Value {
        let mut value = json!({
            "githubUrl": self.github_url,
            "rawRoot": self.raw_root,
            "ownerAvatar": self.owner_avatar,
            "sourcesLoaded": self.sources_loaded,
            "checkedAt": self.checked_at,
            "upstreamAhead": self.upstream_ahead,
        });
        if let Some(object) = value.as_object_mut() {
            object.insert("metadata".to_owned(), json!(&self.metadata));
            if let Some(pending) = &self.pending_metadata {
                object.insert("previewMetadata".to_owned(), json!(pending));
            }
            if self.upstream_ahead {
                // Without a pending block the newest upstream metadata is
                // unknown; signal the check instead of inventing values.
                object.insert("needsConfirm".to_owned(), Value::Bool(true));
            }
        }
        value
    }

    pub(crate) fn read_json(&self, target: &RepositoryTarget) -> CoreResult<Value> {
        let mut value = self.details_json(target)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| CoreError::new("internal_error", "仓库快照序列化失败", false))?;
        object.insert(
            "sourceJson".to_owned(),
            Value::String(self.source_json.clone()),
        );
        Ok(value)
    }

    /// The detail-view payload: metadata and README, with the same field names
    /// the full read returns so the client keeps one model.
    fn readme_json(&self, target: &RepositoryTarget) -> CoreResult<Value> {
        self.details_json(target)
    }

    fn details_json(&self, target: &RepositoryTarget) -> CoreResult<Value> {
        let mut value = self.preview_json();
        let object = value
            .as_object_mut()
            .ok_or_else(|| CoreError::new("internal_error", "仓库快照序列化失败", false))?;
        object.insert("readme".to_owned(), Value::String(self.readme.clone()));
        object.insert(
            "iconUrl".to_owned(),
            Value::String(
                self.metadata
                    .asset_url(&self.raw_root, &self.metadata.icon)?,
            ),
        );
        object.insert(
            "publisherAvatarUrl".to_owned(),
            Value::String(self.metadata.resolved_avatar(target)?),
        );
        object.insert(
            "repositoryVersion".to_owned(),
            Value::String(self.metadata.version.clone()),
        );
        object.insert(
            "repositoryVersionMode".to_owned(),
            Value::String(self.metadata.version_mode.clone()),
        );
        object.insert(
            "categories".to_owned(),
            serde_json::to_value(&self.metadata.categories)
                .map_err(|_| CoreError::new("internal_error", "仓库分类序列化失败", false))?,
        );
        Ok(value)
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Owns one storage root and reads snapshots through one transport.
pub(crate) struct MarketStore {
    directory: PathBuf,
    transport: Box<dyn Transport>,
    session: String,
}

impl MarketStore {
    pub(crate) fn open(storage_root: &str, transport: Box<dyn Transport>) -> CoreResult<Self> {
        Self::open_with_session(storage_root, transport, PROCESS_SESSION)
    }

    fn open_with_session(
        storage_root: &str,
        transport: Box<dyn Transport>,
        session: &str,
    ) -> CoreResult<Self> {
        let directory = validate_storage_root(storage_root)?;
        Ok(Self {
            directory,
            transport,
            session: session.to_owned(),
        })
    }

    fn cache_file(&self, target: &RepositoryTarget) -> PathBuf {
        cache_path(&self.directory, target)
    }

    fn load(&self, target: &RepositoryTarget) -> CoreResult<Option<RepositorySnapshot>> {
        let path = self.cache_file(target);
        if !path.is_file() {
            return Ok(None);
        }
        let metadata = std::fs::metadata(&path).map_err(CoreError::io)?;
        if metadata.len() as usize > CACHE_LIMIT {
            return Err(CoreError::invalid("仓库缓存超过容量上限"));
        }
        let bytes = std::fs::read(&path).map_err(CoreError::io)?;
        serde_json::from_slice::<RepositorySnapshot>(&bytes)
            .map(Some)
            .map_err(|_| CoreError::parse("仓库缓存损坏"))
    }

    fn save(&self, snapshot: &RepositorySnapshot) -> CoreResult<()> {
        std::fs::create_dir_all(&self.directory).map_err(CoreError::io)?;
        let path = self
            .directory
            .join(format!("{}.json", cache_key(&snapshot.github_url)));
        let bytes = serde_json::to_vec(snapshot)
            .map_err(|_| CoreError::new("internal_error", "仓库缓存序列化失败", false))?;
        if bytes.len() > CACHE_LIMIT {
            return Err(CoreError::invalid("仓库缓存超过容量上限"));
        }
        crate::library::atomic_write(&path, &bytes, false)
    }

    fn read_metadata(
        &self,
        target: &RepositoryTarget,
        fresh: bool,
    ) -> CoreResult<RepositoryMetadata> {
        let bytes = self.transport.get(
            &target.raw_url("lzpmarket.json")?,
            METADATA_LIMIT,
            fresh,
            &|bytes| RepositoryMetadata::parse(bytes, target).map(|_| ()),
        )?;
        RepositoryMetadata::parse(&bytes, target)
    }

    fn session_key(&self, target: &RepositoryTarget) -> String {
        format!(
            "{}\n{}\n{}",
            self.session,
            self.directory.to_string_lossy(),
            target.canonical
        )
    }

    /// The README body this session already holds for the displayed metadata.
    fn session_readme(&self, target: &RepositoryTarget) -> CoreResult<Option<RepositorySnapshot>> {
        let entries = SESSION_READMES
            .lock()
            .map_err(|_| CoreError::new("internal_error", "README 会话缓存锁已损坏", false))?;
        Ok(entries.get(&self.session_key(target)).cloned())
    }

    fn remember_session(
        &self,
        target: &RepositoryTarget,
        snapshot: RepositorySnapshot,
    ) -> CoreResult<()> {
        let mut entries = SESSION_READMES
            .lock()
            .map_err(|_| CoreError::new("internal_error", "README 会话缓存锁已损坏", false))?;
        entries.insert(self.session_key(target), snapshot);
        Ok(())
    }

    /// A preview that observed changed metadata makes the remembered body
    /// stale: the next detail read must fetch the body that matches it.
    fn invalidate_session_on_change(
        &self,
        target: &RepositoryTarget,
        metadata: &RepositoryMetadata,
        force: bool,
    ) -> CoreResult<()> {
        let mut entries = SESSION_READMES
            .lock()
            .map_err(|_| CoreError::new("internal_error", "README 会话缓存锁已损坏", false))?;
        let key = self.session_key(target);
        // Any user-triggered refresh drops the body: the published text may
        // have changed while the version stayed the same.
        if force
            || entries
                .get(&key)
                .is_some_and(|snapshot| snapshot.metadata != *metadata)
        {
            entries.remove(&key);
        }
        Ok(())
    }

    /// Metadata-only snapshot. A cached snapshot is reused as-is until its TTL
    /// expires, so listing market rows reads each repository once. The encrypted
    /// source document is never requested here. `force` re-reads the metadata
    /// inside the TTL, which is what a manual "check for an update" does.
    pub(crate) fn preview(
        &self,
        target: &RepositoryTarget,
        force: bool,
    ) -> CoreResult<RepositorySnapshot> {
        // Short critical section: only the cache file is touched.
        let cached = {
            let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
            self.load(target)?
        };
        if let Some(cached) = &cached {
            if !force && fresh_enough(cached.checked_at) {
                return Ok(cached.clone());
            }
        }
        // Network read outside the lock, so one slow repository never blocks
        // every other preview or read.
        let metadata = self.read_metadata(target, force)?;
        self.invalidate_session_on_change(target, &metadata, force)?;
        // Commit under the lock, re-reading the current file first: a parallel
        // read may have written a complete snapshot while this preview was in
        // flight, and that snapshot must never be dropped.
        let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
        let current = self.load(target)?;
        let snapshot = merge_preview(target, current, metadata)?;
        self.save(&snapshot)?;
        Ok(snapshot)
    }

    /// Complete snapshot. Without `force`, an unchanged version reuses the
    /// decoded sources and the saved categories, so only a version whose
    /// sources are not yet decoded reads and decodes `sources.lzp`. With
    /// `force`, the check re-fetches and re-validates the metadata,
    /// `sources.lzp` and the README even at an unchanged version, which is what
    /// the catalog upload needs. The stored snapshot is replaced only after
    /// metadata, `sources.lzp` and the README all validate.
    pub(crate) fn read(
        &self,
        target: &RepositoryTarget,
        force: bool,
    ) -> CoreResult<RepositorySnapshot> {
        let cached = {
            let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
            self.load(target)?
        };
        if let Some(cached) = &cached {
            if cached.sources_loaded
                && !force
                && !cached.upstream_ahead
                && fresh_enough(cached.checked_at)
            {
                let readme = self.session_readme_body(target, &cached.metadata)?;
                let snapshot = cached.clone().with_readme(readme);
                self.remember_session(target, snapshot.clone())?;
                return Ok(snapshot);
            }
        }
        // Every network read happens outside the lock.
        let mut metadata = self.read_metadata(target, force)?;
        // Keep the pre-refresh session body aside: a forced check that keeps a
        // newer installed metadata may still reuse the body for that identity.
        let prior_session = self.session_readme(target)?;
        self.invalidate_session_on_change(target, &metadata, force)?;
        let mut source_json = String::new();
        let mut sources_loaded = false;
        let mut readme: Option<String> = None;
        let mut downgraded = false;
        if let Some(cached) = &cached {
            if cached.sources_loaded && cached.metadata.version_mode == metadata.version_mode {
                let ordering = protocol::compare_versions(
                    &metadata.version_mode,
                    &metadata.version,
                    &cached.metadata.version,
                )?;
                // An older upstream metadata never downgrades a newer cached
                // snapshot, and a same version only reuses the cache when this
                // is not a forced check. A forced read is a real full check: it
                // must re-fetch and re-validate `sources.lzp` rather than trust
                // an unverified cache, otherwise a damaged upstream document
                // would pass the in-app verification.
                let reuse = matches!(ordering, std::cmp::Ordering::Less)
                    || (!force && ordering == std::cmp::Ordering::Equal);
                if reuse {
                    downgraded = ordering == std::cmp::Ordering::Less;
                    if downgraded {
                        // The cache is newer than upstream; keep its snapshot.
                        metadata = cached.metadata.clone();
                    }
                    source_json = cached.source_json.clone();
                    sources_loaded = true;
                    // A downgraded compare keeps the cached metadata, so the
                    // body at HEAD belongs to the newer upstream document.
                    // Only a session body that matches the kept metadata may
                    // stand in; a forced check never pairs the new body with
                    // the old metadata.
                    if !force || downgraded {
                        readme = prior_session
                            .as_ref()
                            .filter(|session| session.metadata == metadata)
                            .map(|session| session.readme.clone());
                    }
                }
            }
        }
        if !sources_loaded {
            let container = self.transport.get(
                &target.raw_url(&metadata.sources)?,
                protocol::MAX_ENCRYPTED_BYTES,
                force,
                &|bytes| {
                    let plain = protocol::decode(bytes)?;
                    crate::library::validate_market_source_bytes(&plain).map(|_| ())
                },
            )?;
            let plain = protocol::decode(&container)?;
            // One shared v2 validator: a bad document is rejected outright
            // rather than partially imported.
            crate::library::validate_market_source_bytes(&plain)?;
            source_json = String::from_utf8(plain)
                .map_err(|_| CoreError::parse("源文档不是有效的 UTF-8 JSON"))?;
            sources_loaded = true;
        }
        let readme = match readme {
            Some(readme) => readme,
            // A forced check that kept newer cached metadata must not adopt the
            // current HEAD body; it stops at the verified sources instead.
            None if force && downgraded => String::new(),
            None => self.read_readme(target, &metadata)?,
        };
        // A validated full read clears any pending-update marker from preview.
        // One critical section decides keep-or-save and commits, so no parallel
        // read can slip a newer snapshot in between. The kept snapshot is only
        // cloned here; its README is resolved after the lock is released, so
        // one body never blocks every repository.
        enum Outcome {
            Keep(RepositorySnapshot),
            Saved(RepositorySnapshot),
        }
        let outcome = {
            let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
            let keep = match self.load(target)? {
                Some(current) if current.metadata.version_mode == metadata.version_mode => {
                    match protocol::compare_versions(
                        &current.metadata.version_mode,
                        &current.metadata.version,
                        &metadata.version,
                    )? {
                        // A snapshot committed while this read was in flight is
                        // always newer; a slow forced v1 must never write over
                        // the newer v2 that already landed.
                        std::cmp::Ordering::Greater => Some(current),
                        // Same version: only a non-forced read reuses the cache.
                        // A forced check has re-validated `sources.lzp` and may
                        // replace the snapshot at an unchanged version.
                        std::cmp::Ordering::Equal
                            if !force && current.sources_loaded && !current.upstream_ahead =>
                        {
                            Some(current)
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            match keep {
                Some(current) => Outcome::Keep(current),
                None => {
                    let snapshot = RepositorySnapshot::from_parts(
                        target,
                        metadata,
                        source_json,
                        readme,
                        sources_loaded,
                        None,
                        false,
                    );
                    self.save(&snapshot)?;
                    Outcome::Saved(snapshot)
                }
            }
        };
        match outcome {
            Outcome::Keep(current) => self.keep_with_session_readme(target, current),
            Outcome::Saved(snapshot) => {
                self.remember_session(target, snapshot.clone())?;
                Ok(snapshot)
            }
        }
    }

    /// Detail read: metadata plus README, never `sources.lzp` and never an
    /// installed snapshot replacement.
    ///
    /// The metadata read bypasses the TTL, so a new client session knows the
    /// current published version before it fetches a body. The README itself
    /// always comes from the network the first time this session displays that
    /// metadata, and only the currently displayed metadata identity is kept in
    /// the session map.
    pub(crate) fn readme(
        &self,
        target: &RepositoryTarget,
        force: bool,
    ) -> CoreResult<RepositorySnapshot> {
        let lock = readme_lock(&self.session_key(target));
        let _guard = lock
            .lock()
            .map_err(|_| CoreError::new("internal_error", "README 读取锁已损坏", false))?;
        let remembered = if force {
            None
        } else {
            self.session_readme(target)?
        };
        if let Some(session) = remembered {
            return Ok(session);
        }
        // One metadata read serves both the detail view and the cache merge. The
        // detail view describes the metadata actually served by upstream now,
        // even when that is older than the installed snapshot; only the disk
        // snapshot refuses to downgrade.
        let displayed = self.read_metadata(target, true)?;
        self.invalidate_session_on_change(target, &displayed, true)?;
        let cached = {
            let _guard = STORE_LOCK.lock().map_err(|_| store_lock_error())?;
            let current = self.load(target)?;
            let merged = merge_preview(target, current.clone(), displayed.clone())?;
            self.save(&merged)?;
            current
        };
        let readme = self.read_readme(target, &displayed)?;
        let (source_json, sources_loaded) = match &cached {
            Some(cached) if cached.sources_loaded && cached.metadata == displayed => {
                (cached.source_json.clone(), true)
            }
            _ => (String::new(), false),
        };
        let snapshot = RepositorySnapshot::from_parts(
            target,
            displayed,
            source_json,
            readme,
            sources_loaded,
            None,
            false,
        );
        self.remember_session(target, snapshot.clone())?;
        Ok(snapshot)
    }

    fn read_readme(
        &self,
        target: &RepositoryTarget,
        metadata: &RepositoryMetadata,
    ) -> CoreResult<String> {
        let bytes = self.transport.get(
            &target.raw_url(&metadata.readme)?,
            README_LIMIT,
            true,
            &|bytes| {
                std::str::from_utf8(bytes)
                    .map(|_| ())
                    .map_err(|_| CoreError::parse("README 不是有效的 UTF-8 文本"))
            },
        )?;
        String::from_utf8(bytes).map_err(|_| CoreError::parse("README 不是有效的 UTF-8 文本"))
    }

    /// Returns an already committed snapshot with this session's body for its
    /// own metadata. The caller has already released `STORE_LOCK`.
    fn keep_with_session_readme(
        &self,
        target: &RepositoryTarget,
        current: RepositorySnapshot,
    ) -> CoreResult<RepositorySnapshot> {
        let readme = self.session_readme_body(target, &current.metadata)?;
        let snapshot = current.with_readme(readme);
        self.remember_session(target, snapshot.clone())?;
        Ok(snapshot)
    }

    /// Reuses this session's body for the same metadata, otherwise reads it now
    /// and records it, so a disk snapshot never restores a README.
    fn session_readme_body(
        &self,
        target: &RepositoryTarget,
        metadata: &RepositoryMetadata,
    ) -> CoreResult<String> {
        if let Some(session) = self
            .session_readme(target)?
            .filter(|session| session.metadata == *metadata)
        {
            return Ok(session.readme);
        }
        self.read_readme(target, metadata)
    }

    /// Reports the cached state without touching the network.
    pub(crate) fn cache_state(&self, target: &RepositoryTarget) -> Value {
        let snapshot = self.load(target).ok().flatten();
        match snapshot {
            None => json!({
                "githubUrl": target.canonical,
                "rawRoot": target.raw_root,
                "ownerAvatar": target.owner_avatar,
                "cached": false,
                "sourcesLoaded": false,
                "checkedAt": 0,
                "upstreamAhead": false,
                "needsConfirm": false,
            }),
            Some(snapshot) => json!({
                "githubUrl": snapshot.github_url,
                "rawRoot": snapshot.raw_root,
                "ownerAvatar": snapshot.owner_avatar,
                "cached": true,
                "sourcesLoaded": snapshot.sources_loaded,
                "checkedAt": snapshot.checked_at,
                "repositoryVersion": snapshot.metadata.version,
                "repositoryVersionMode": snapshot.metadata.version_mode,
                "upstreamAhead": snapshot.upstream_ahead,
                "needsConfirm": snapshot.upstream_ahead,
            }),
        }
    }
}

fn store_lock_error() -> CoreError {
    CoreError::new("internal_error", "仓库缓存锁已损坏", false)
}

/// A transport for the read-only cache paths, which never touch the network.
struct UnusedTransport;

impl Transport for UnusedTransport {
    fn get(
        &self,
        _url: &str,
        _limit: usize,
        _fresh: bool,
        _validate: &dyn Fn(&[u8]) -> CoreResult<()>,
    ) -> CoreResult<Vec<u8>> {
        Err(CoreError::new(
            "internal_error",
            "缓存读取不会访问网络",
            false,
        ))
    }
}

/// Merges freshly previewed metadata into whatever the cache holds right now.
///
/// A complete snapshot is never discarded and never downgraded. The newest
/// upstream metadata the cache already knows is the full snapshot, or the
/// pending marker when an earlier preview saw something newer. A fresh version
/// below that baseline only moves the check timestamp; an equal version
/// refreshes the metadata in place; anything above it is stored as a pending
/// marker beside the snapshot so the next read can re-validate the whole
/// repository.
fn merge_preview(
    target: &RepositoryTarget,
    current: Option<RepositorySnapshot>,
    metadata: RepositoryMetadata,
) -> CoreResult<RepositorySnapshot> {
    let Some(current) = current else {
        return Ok(RepositorySnapshot::from_parts(
            target,
            metadata,
            String::new(),
            String::new(),
            false,
            None,
            false,
        ));
    };
    let known = current
        .pending_metadata
        .as_ref()
        .unwrap_or(&current.metadata);
    // Two versions are only comparable inside one mode; a changed mode is
    // itself a change that must be surfaced, never treated as "not newer".
    let ordering = (metadata.version_mode == known.version_mode)
        .then(|| {
            protocol::compare_versions(&metadata.version_mode, &metadata.version, &known.version)
        })
        .transpose()?;
    if ordering == Some(std::cmp::Ordering::Less) {
        // The preview is older than what the cache already knows. Keep the
        // metadata, the sources and the pending marker untouched; only the
        // check timestamp moves forward.
        return Ok(RepositorySnapshot::from_parts(
            target,
            current.metadata.clone(),
            current.source_json.clone(),
            current.readme.clone(),
            current.sources_loaded,
            current.pending_metadata.clone(),
            current.upstream_ahead,
        ));
    }
    if ordering == Some(std::cmp::Ordering::Equal) && current.pending_metadata.is_none() {
        // Same version, nothing newer seen: refresh the metadata in place and
        // keep the decoded sources and the README.
        return Ok(RepositorySnapshot::from_parts(
            target,
            metadata,
            current.source_json.clone(),
            current.readme.clone(),
            current.sources_loaded,
            None,
            false,
        ));
    }
    // The preview is ahead of the stored snapshot: hold the new metadata as a
    // pending marker and leave the complete snapshot in place.
    Ok(RepositorySnapshot::from_parts(
        target,
        current.metadata.clone(),
        current.source_json.clone(),
        current.readme.clone(),
        current.sources_loaded,
        Some(metadata),
        true,
    ))
}

fn cache_path(directory: &Path, target: &RepositoryTarget) -> PathBuf {
    directory.join(format!("{}_{}.json", target.owner, target.repo))
}

fn fresh_enough(checked_at: u64) -> bool {
    now_ms().saturating_sub(checked_at) < CACHE_TTL_MS
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// The cache file stem for one canonical link: `owner_repo`.
pub(crate) fn cache_key(canonical: &str) -> String {
    canonical
        .trim_start_matches("https://github.com/")
        .replace('/', "_")
}

/// A storage root must be an absolute path without `.` or `..` jumps, using the
/// same helper the source registry validates its own root with.
fn validate_storage_root(storage_root: &str) -> CoreResult<PathBuf> {
    crate::library::validate_absolute_path(Path::new(storage_root), "storageRoot")
}

#[cfg(test)]
mod tests {
    #[test]
    fn public_github_repository_empty_and_oversize_keep_existing_errors() {
        let missing = crate::github_public_transport::validate_body_length(
            0,
            1,
            true,
            super::repository_too_large_error,
            Some(super::repository_missing_error),
        )
        .unwrap_err();
        assert_eq!(missing.code, "repository_file_missing");
        assert!(!missing.retriable);
        let oversized = crate::github_public_transport::validate_body_length(
            2,
            1,
            false,
            super::repository_too_large_error,
            Some(super::repository_missing_error),
        )
        .unwrap_err();
        assert_eq!(oversized.code, "repository_file_too_large");
        assert!(!oversized.retriable);
    }

    use std::{
        collections::BTreeMap,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
        thread,
        time::Duration,
    };

    use super::*;

    #[test]
    fn cache_save_enforces_read_limit_without_replacing_existing_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let target = canonical_target("https://github.com/owner/lzpmarket-x").unwrap();
        let metadata = RepositoryMetadata::parse(
            br#"{"schema":1,"name":"lzpmarket-x","version":"1.0.0","versionMode":"semantic"}"#,
            &target,
        )
        .unwrap();
        let store =
            MarketStore::open(root.path().to_str().unwrap(), Box::new(UnusedTransport)).unwrap();
        let mut snapshot = RepositorySnapshot::from_parts(
            &target,
            metadata,
            String::new(),
            String::new(),
            true,
            None,
            false,
        );
        let overhead = serde_json::to_vec(&snapshot).unwrap().len();
        snapshot.source_json = "x".repeat(CACHE_LIMIT - overhead);
        store.save(&snapshot).unwrap();
        assert_eq!(
            std::fs::metadata(store.cache_file(&target)).unwrap().len(),
            CACHE_LIMIT as u64
        );
        snapshot.source_json.push('x');
        assert!(store.save(&snapshot).is_err());
        assert_eq!(
            std::fs::metadata(store.cache_file(&target)).unwrap().len(),
            CACHE_LIMIT as u64
        );
        assert!(store.load(&target).unwrap().is_some());
    }

    const SAMPLE_SOURCES: &str = r#"{"version":2,"sources":[{"v":2,"id":"local:lanzoumax-tools","kind":1,"title":"工具合集","url":"","categories":["蓝奏云源"],"members":[{"id":"sample-app","parent":"","kind":1,"title":"示例软件","url":"https://example.lanzouy.com/i123456","categories":["蓝奏云源"]}]}]}"#;

    const METADATA_URL: &str =
        "https://raw.githubusercontent.com/owner/lzpmarket-x/HEAD/lzpmarket.json";
    const SOURCES_URL: &str =
        "https://raw.githubusercontent.com/owner/lzpmarket-x/HEAD/sources.lzp";
    const README_URL: &str = "https://raw.githubusercontent.com/owner/lzpmarket-x/HEAD/README.md";

    /// One in-memory repository root. Files can be swapped between calls, and a
    /// one-shot gate holds the next `lzpmarket.json` request open so a test can
    /// interleave two operations deterministically.
    struct Fixture {
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        hits: AtomicUsize,
        urls: Mutex<Vec<(String, bool)>>,
        gate_armed: AtomicBool,
        gate_url: Mutex<String>,
        gate_engaged: AtomicBool,
        gate_open: AtomicBool,
    }

    impl Fixture {
        fn new(metadata: &str) -> Arc<Self> {
            let mut files = BTreeMap::new();
            files.insert(METADATA_URL.to_owned(), metadata.as_bytes().to_vec());
            files.insert(
                SOURCES_URL.to_owned(),
                protocol::encode(SAMPLE_SOURCES.as_bytes()).expect("encode"),
            );
            files.insert(README_URL.to_owned(), b"# fixture".to_vec());
            Arc::new(Self {
                files: Mutex::new(files),
                hits: AtomicUsize::new(0),
                urls: Mutex::new(Vec::new()),
                gate_armed: AtomicBool::new(false),
                gate_url: Mutex::new(METADATA_URL.to_owned()),
                gate_engaged: AtomicBool::new(false),
                gate_open: AtomicBool::new(false),
            })
        }

        fn replace(&self, url: &str, body: &[u8]) {
            self.files
                .lock()
                .unwrap()
                .insert(url.to_owned(), body.to_vec());
        }

        fn arm_metadata_gate(&self) {
            self.arm_gate(METADATA_URL);
        }

        fn arm_gate(&self, url: &str) {
            *self.gate_url.lock().unwrap() = url.to_owned();
            self.gate_engaged.store(false, Ordering::SeqCst);
            self.gate_open.store(false, Ordering::SeqCst);
            self.gate_armed.store(true, Ordering::SeqCst);
        }

        fn wait_for_gate(&self) {
            while !self.gate_engaged.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(2));
            }
        }

        fn open_gate(&self) {
            self.gate_open.store(true, Ordering::SeqCst);
            while self.gate_engaged.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(2));
            }
        }

        fn requests(&self) -> Vec<String> {
            self.urls
                .lock()
                .unwrap()
                .iter()
                .map(|(url, _)| url.clone())
                .collect()
        }
    }

    impl Transport for Arc<Fixture> {
        fn get(
            &self,
            url: &str,
            limit: usize,
            fresh: bool,
            validate: &dyn Fn(&[u8]) -> CoreResult<()>,
        ) -> CoreResult<Vec<u8>> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            self.urls.lock().unwrap().push((url.to_owned(), fresh));
            let key = url.split('?').next().unwrap_or(url);
            let gated = *self.gate_url.lock().unwrap() == key;
            let body = if gated && self.gate_armed.swap(false, Ordering::SeqCst) {
                // A gated request serves the body published when it arrived,
                // then waits, so a later concurrent commit cannot rewrite it.
                let body = self.files.lock().unwrap().get(key).cloned();
                self.gate_engaged.store(true, Ordering::SeqCst);
                while !self.gate_open.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(2));
                }
                self.gate_engaged.store(false, Ordering::SeqCst);
                body
            } else {
                self.files.lock().unwrap().get(key).cloned()
            };
            match body {
                Some(bytes) if bytes.len() <= limit && !bytes.is_empty() => {
                    validate(&bytes)?;
                    Ok(bytes)
                }
                Some(bytes) if bytes.is_empty() => Err(repository_missing_error()),
                Some(_) => Err(CoreError::new("repository_file_too_large", "超限", false)),
                None => Err(CoreError::new("repository_file_missing", "缺文件", false)),
            }
        }
    }

    fn metadata_json(version: &str, mode: &str) -> String {
        json!({
            "schema": 1,
            "name": "lzpmarket-x",
            "title": "Fixture",
            "version": version,
            "versionMode": mode,
            "publisherAvatar": "assets/avatar.webp",
            "icon": "assets/icon.webp",
            "readme": "README.md",
            "sources": "sources.lzp",
            "categories": ["蓝奏云源"]
        })
        .to_string()
    }

    fn target() -> RepositoryTarget {
        canonical_target("https://github.com/owner/lzpmarket-x").unwrap()
    }

    fn store(directory: &Path, fixture: &Arc<Fixture>) -> MarketStore {
        let transport: Box<dyn Transport> = Box::new(Arc::clone(fixture));
        MarketStore::open(&directory.to_string_lossy(), transport).unwrap()
    }

    fn store_in_session(directory: &Path, fixture: &Arc<Fixture>, session: &str) -> MarketStore {
        let transport: Box<dyn Transport> = Box::new(Arc::clone(fixture));
        MarketStore::open_with_session(&directory.to_string_lossy(), transport, session).unwrap()
    }

    #[test]
    fn canonical_link_rejects_a_path_inside_the_repository() {
        for good in [
            "https://github.com/owner/repo",
            "https://github.com/owner/repo/",
            "https://github.com/owner/repo.git",
        ] {
            let parsed = canonical_target(good).unwrap_or_else(|error| panic!("{good}: {error:?}"));
            assert_eq!(parsed.canonical, "https://github.com/owner/repo");
            assert_eq!(
                parsed.raw_root,
                "https://raw.githubusercontent.com/owner/repo/HEAD/"
            );
        }
        for bad in [
            "https://github.com/owner/repo/tree/main",
            "https://github.com/owner/repo/blob/main/README.md",
            "http://github.com/owner/repo",
            "https://raw.githubusercontent.com/owner/repo",
            "https://github.com/owner",
        ] {
            assert!(canonical_target(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn raw_url_percent_encodes_reserved_characters_and_allows_utf8() {
        let target = target();
        let url = target.raw_url("assets/icon #1.webp").unwrap();
        assert!(url.contains("%20"), "{url}");
        assert!(url.contains("%23"), "{url}");
        assert!(!url.contains("#1"), "reserved character leaked: {url}");
        assert!(target.raw_url("assets/中文.png").is_ok());
        for bad in [
            "../escape",
            "/etc/passwd",
            "a\\b",
            "assets//x",
            "assets/./x",
        ] {
            assert!(target.raw_url(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn preview_reads_metadata_only_and_never_decodes_the_sources() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);

        let snapshot = store.preview(&target(), false).unwrap();
        assert!(!snapshot.sources_loaded);
        assert!(snapshot.source_json.is_empty());
        assert_eq!(snapshot.metadata.version, "1.0.0");
        assert_eq!(snapshot.metadata.publisher, "owner");
        assert_eq!(
            snapshot.metadata.resolved_avatar(&target()).unwrap(),
            "https://raw.githubusercontent.com/owner/lzpmarket-x/HEAD/assets/avatar.webp"
        );
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 1);
        assert_eq!(store.cache_state(&target())["sourcesLoaded"], false);
    }

    #[test]
    fn read_loads_and_validates_the_sources_then_reuses_the_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);

        let snapshot = store.read(&target(), false).unwrap();
        assert!(snapshot.sources_loaded);
        assert_eq!(snapshot.source_json, SAMPLE_SOURCES);
        assert_eq!(snapshot.readme, "# fixture");
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 3);
        assert_eq!(
            cached_repository_sources(&directory.path().to_string_lossy(), &target().canonical)
                .unwrap(),
            Some(SAMPLE_SOURCES.as_bytes().to_vec())
        );
        assert!(crate::library::validate_market_source_bytes(SAMPLE_SOURCES.as_bytes()).is_ok());

        // A second read inside the TTL and a preview both reuse the snapshot.
        let again = store.read(&target(), false).unwrap();
        assert!(again.sources_loaded);
        let preview = store.preview(&target(), false).unwrap();
        assert!(preview.sources_loaded);
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_bad_container_leaves_the_previous_snapshot_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        store.read(&target(), false).unwrap();

        fixture.replace(SOURCES_URL, b"LZP1-not-a-real-container");
        let error = store.read(&target(), true).unwrap_err();
        assert_eq!(error.code, "lzp_bad_zlib");
        // The complete snapshot survives a failed refresh.
        let snapshot = store.read(&target(), false).unwrap();
        assert!(snapshot.sources_loaded);
        assert_eq!(snapshot.source_json, SAMPLE_SOURCES);
    }

    #[test]
    fn a_version_mode_change_keeps_the_full_snapshot_and_marks_an_update() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        store.read(&target(), false).unwrap();

        // The upstream repository switches to `date`; the versions are never
        // compared across modes. The forced preview reads through the TTL so
        // the change is actually observed.
        fixture.replace(METADATA_URL, metadata_json("2026.10.16", "date").as_bytes());
        let preview = store.preview(&target(), true).unwrap();
        assert!(preview.sources_loaded, "the full sources must stay cached");
        assert_eq!(preview.source_json, SAMPLE_SOURCES);
        assert!(preview.upstream_ahead);
        assert_eq!(
            preview.preview_json()["previewMetadata"]["versionMode"],
            "date"
        );
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 4);

        // A full read adopts the new mode and clears the pending marker.
        let refreshed = store.read(&target(), false).unwrap();
        assert!(!refreshed.upstream_ahead);
        assert_eq!(refreshed.metadata.version_mode, "date");
        assert!(refreshed.sources_loaded);
    }

    #[test]
    fn a_numeric_version_mode_switch_is_still_an_upstream_update() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        store.read(&target(), false).unwrap();

        // The switch to `integer` makes the versions incomparable inside one
        // ordering, but a changed mode is itself a change: the preview must
        // still mark the update and publish the new metadata as pending. The
        // forced preview reads through the TTL so the change is observed.
        fixture.replace(METADATA_URL, metadata_json("42", "integer").as_bytes());
        let preview = store.preview(&target(), true).unwrap();
        assert!(preview.upstream_ahead);
        assert!(preview.sources_loaded, "the full sources must stay cached");
        assert_eq!(preview.metadata.version_mode, "semantic");
        assert_eq!(preview.metadata.version, "1.0.0");
        assert_eq!(
            preview.preview_json()["previewMetadata"]["versionMode"],
            "integer"
        );
        assert_eq!(preview.preview_json()["previewMetadata"]["version"], "42");
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 4);

        let refreshed = store.read(&target(), false).unwrap();
        assert!(!refreshed.upstream_ahead);
        assert_eq!(refreshed.metadata.version_mode, "integer");
        assert!(refreshed.sources_loaded);
    }

    #[test]
    fn an_older_upstream_preview_keeps_the_newer_complete_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        let committed = store.read(&target(), false).unwrap();
        assert!(committed.sources_loaded);
        let checked_at = committed.checked_at;

        // Upstream advertises an older version than the full snapshot already
        // stored; the preview must not downgrade the metadata or the sources.
        fixture.replace(METADATA_URL, metadata_json("0.9.0", "semantic").as_bytes());
        let preview = store.preview(&target(), true).unwrap();
        assert!(!preview.upstream_ahead);
        assert!(preview.sources_loaded, "the full sources must stay cached");
        assert_eq!(preview.metadata.version, "1.0.0");
        assert_eq!(preview.source_json, SAMPLE_SOURCES);
        assert!(
            preview.readme.is_empty(),
            "a metadata preview carries no README body"
        );
        assert!(preview.checked_at >= checked_at);
        assert!(preview.preview_json().get("previewMetadata").is_none());
        // Only the initial full read fetched the body; the preview did not.
        let requests = fixture.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests
                .iter()
                .filter(|url| url.starts_with(README_URL))
                .count(),
            1
        );

        // The downgraded metadata never reaches the on-disk snapshot either.
        let on_disk = store.cache_state(&target());
        assert_eq!(on_disk["repositoryVersion"], "1.0.0");
        assert_eq!(on_disk["sourcesLoaded"], true);
        assert_eq!(
            cached_repository_sources(&directory.path().to_string_lossy(), &target().canonical)
                .unwrap(),
            Some(SAMPLE_SOURCES.as_bytes().to_vec())
        );
    }

    #[test]
    fn a_forced_same_version_read_rejects_broken_upstream_sources() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        store.read(&target(), false).unwrap();

        // The catalog upload path forces a real, complete detection. A damaged
        // same-version `sources.lzp` must fail the check rather than pass on a
        // cached copy.
        fixture.replace(SOURCES_URL, b"LZP1-not-a-real-container");
        let error = store.read(&target(), true).unwrap_err();
        assert_eq!(error.code, "lzp_bad_zlib");

        // The previous validated full snapshot survives the rejected refresh.
        fixture.replace(
            SOURCES_URL,
            &protocol::encode(SAMPLE_SOURCES.as_bytes()).expect("encode"),
        );
        let snapshot = store.read(&target(), false).unwrap();
        assert!(snapshot.sources_loaded);
        assert_eq!(snapshot.source_json, SAMPLE_SOURCES);
        assert_eq!(snapshot.metadata.version, "1.0.0");
    }

    #[test]
    fn a_forced_read_never_downgrades_an_older_upstream_version() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        store.read(&target(), false).unwrap();

        // Upstream regresses to an older version. Even a forced full check
        // keeps the newer validated snapshot instead of adopting it.
        fixture.replace(METADATA_URL, metadata_json("0.9.0", "semantic").as_bytes());
        let snapshot = store.read(&target(), true).unwrap();
        assert!(snapshot.sources_loaded);
        assert_eq!(snapshot.metadata.version, "1.0.0");
        assert_eq!(snapshot.source_json, SAMPLE_SOURCES);
        assert_eq!(snapshot.readme, "# fixture");
        assert!(!snapshot.upstream_ahead);

        let on_disk = store.cache_state(&target());
        assert_eq!(on_disk["repositoryVersion"], "1.0.0");
        assert_eq!(on_disk["sourcesLoaded"], true);
    }

    #[test]
    fn a_stale_preview_never_overwrites_a_complete_snapshot_written_meanwhile() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let main_store = store(directory.path(), &fixture);
        let link = target();

        // Preview A starts its metadata read first and is held on the gate.
        fixture.arm_metadata_gate();
        let worker_fixture = Arc::clone(&fixture);
        let worker_directory = directory.path().to_path_buf();
        let worker_link = link.clone();
        let worker = thread::spawn(move || {
            let worker_store = store(&worker_directory, &worker_fixture);
            worker_store.preview(&worker_link, false).unwrap()
        });
        fixture.wait_for_gate();

        // The upstream moves on and a full read commits the newer complete
        // snapshot while the preview still holds the 1.0.0 metadata it read.
        fixture.replace(METADATA_URL, metadata_json("2.0.0", "semantic").as_bytes());
        let committed = main_store.read(&target(), false).unwrap();
        assert!(committed.sources_loaded);
        assert_eq!(committed.metadata.version, "2.0.0");

        fixture.open_gate();
        let stale_preview = worker.join().unwrap();

        assert!(
            stale_preview.sources_loaded,
            "the preview dropped the full sources"
        );
        assert_eq!(stale_preview.source_json, SAMPLE_SOURCES);
        assert_eq!(
            stale_preview.metadata.version, "2.0.0",
            "the stale preview downgraded the committed snapshot"
        );
        assert!(!stale_preview.upstream_ahead);
        assert!(
            stale_preview
                .preview_json()
                .get("previewMetadata")
                .is_none(),
            "a stale preview must not invent a pending update"
        );

        let on_disk = main_store.cache_state(&link);
        assert_eq!(on_disk["sourcesLoaded"], true);
        assert_eq!(on_disk["repositoryVersion"], "2.0.0");
        assert_eq!(
            cached_repository_sources(&directory.path().to_string_lossy(), &link.canonical)
                .unwrap(),
            Some(SAMPLE_SOURCES.as_bytes().to_vec())
        );
    }

    #[test]
    fn readme_action_reads_metadata_and_readme_without_sources_and_reuses_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);

        let first = store.readme(&target(), false).unwrap();
        assert_eq!(first.readme, "# fixture");
        assert!(!first.sources_loaded);
        assert_eq!(first.metadata.version, "1.0.0");
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 2);

        let second = store.readme(&target(), false).unwrap();
        assert_eq!(second.readme, "# fixture");
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 2);

        let restarted = store_in_session(directory.path(), &fixture, "restart");
        let refreshed = restarted.readme(&target(), false).unwrap();
        assert_eq!(refreshed.readme, "# fixture");
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn a_forced_readme_refreshes_the_body_and_a_version_change_invalidates_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);

        store.readme(&target(), false).unwrap();
        fixture.replace(README_URL, b"# newer");
        let forced = store.readme(&target(), true).unwrap();
        assert_eq!(forced.readme, "# newer");
        assert_eq!(fixture.hits.load(Ordering::SeqCst), 4);

        fixture.replace(METADATA_URL, metadata_json("2.0.0", "semantic").as_bytes());
        store.preview(&target(), true).unwrap();
        let after = store.readme(&target(), false).unwrap();
        assert_eq!(after.metadata.version, "2.0.0");
        assert_eq!(after.readme, "# newer");
    }

    #[test]
    fn readme_is_never_restored_from_the_disk_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);

        let full = store.read(&target(), false).unwrap();
        assert!(full.sources_loaded);
        assert_eq!(full.readme, "# fixture");
        let cache_file = directory.path().join("owner_lzpmarket-x.json");
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
        assert!(on_disk.get("readme").is_none());

        let before = fixture.requests().len();
        let restarted = store_in_session(directory.path(), &fixture, "restart");
        let details = restarted.readme(&target(), false).unwrap();
        assert!(details.sources_loaded);
        assert_eq!(details.readme, "# fixture");
        // A fresh session reads the current metadata and the body again; the
        // disk snapshot never supplies the README and `sources.lzp` is untouched.
        let all_requests = fixture.requests();
        let replay = &all_requests[before..];
        assert_eq!(replay.len(), 2);
        assert!(replay.iter().all(|url| !url.ends_with("sources.lzp")));
    }

    #[test]
    fn readme_reads_request_a_fresh_body_while_metadata_preview_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);

        store.preview(&target(), false).unwrap();
        store.readme(&target(), false).unwrap();

        let requests = fixture.urls.lock().unwrap().clone();
        let readme = requests
            .iter()
            .find(|(url, _)| url.starts_with(README_URL))
            .expect("README request");
        assert!(readme.1, "README must bypass the HTTP cache");
        let preview = requests
            .iter()
            .find(|(url, fresh)| url.starts_with(METADATA_URL) && !*fresh)
            .expect("metadata request");
        assert!(!preview.1, "a normal preview keeps the shared cache");
    }

    #[test]
    fn readme_details_follow_the_upstream_rollback_while_the_disk_snapshot_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        store.read(&target(), false).unwrap();

        // Upstream rolls back and publishes a different README. The detail view
        // must describe that rollback with the matching body, while the
        // installed sources and version stay at 1.0.0 on disk.
        fixture.replace(METADATA_URL, metadata_json("0.9.0", "semantic").as_bytes());
        fixture.replace(README_URL, b"# rolled back");
        // A manual refresh bypasses this session's body, so the rollback and its
        // matching text are both observed.
        let details = store.readme(&target(), true).unwrap();
        assert_eq!(details.metadata.version, "0.9.0");
        assert_eq!(details.readme, "# rolled back");

        let on_disk = store.cache_state(&target());
        assert_eq!(on_disk["repositoryVersion"], "1.0.0");
        assert_eq!(on_disk["sourcesLoaded"], true);
        assert_eq!(
            cached_repository_sources(&directory.path().to_string_lossy(), &target().canonical)
                .unwrap(),
            Some(SAMPLE_SOURCES.as_bytes().to_vec())
        );
    }

    #[test]
    fn a_legacy_snapshot_with_a_readme_body_still_loads_and_drops_it() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let store = store(directory.path(), &fixture);
        store.read(&target(), false).unwrap();

        let cache_file = directory.path().join("owner_lzpmarket-x.json");
        let mut legacy: Value =
            serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
        legacy["readme"] = Value::String("x".repeat(README_LIMIT));
        std::fs::write(&cache_file, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let loaded = store.cache_state(&target());
        assert_eq!(loaded["sourcesLoaded"], true);
        let preview = store.preview(&target(), true).unwrap();
        assert_eq!(preview.source_json, SAMPLE_SOURCES);
        let rewritten: Value =
            serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
        assert!(rewritten.get("readme").is_none());
    }

    #[test]
    fn production_request_builder_adds_a_monotonic_refresh_and_no_cache_header() {
        let client = crate::github_public_transport::anonymous_client().unwrap();
        let plain_url = repository_request_url(README_URL, false).unwrap();
        let plain = crate::github_public_transport::build_get_request(&client, plain_url, false)
            .build()
            .unwrap();
        assert_eq!(plain.url().as_str(), README_URL);
        assert!(plain
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .is_none());
        let first = crate::github_public_transport::build_get_request(
            &client,
            repository_request_url(README_URL, true).unwrap(),
            true,
        )
        .build()
        .unwrap();
        let second = crate::github_public_transport::build_get_request(
            &client,
            repository_request_url(README_URL, true).unwrap(),
            true,
        )
        .build()
        .unwrap();
        assert_eq!(
            first.headers().get(reqwest::header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_ne!(first.url().as_str(), second.url().as_str());
        for request in [&first, &second] {
            assert!(request.url().query().unwrap().starts_with("lzp-refresh="));
        }
    }

    #[test]
    fn a_slow_forced_read_never_overwrites_a_newer_snapshot_committed_meanwhile() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(&metadata_json("1.0.0", "semantic"));
        let link = target();

        // The forced v1 read is held on its metadata request.
        fixture.arm_gate(METADATA_URL);
        let slow_fixture = Arc::clone(&fixture);
        let slow_directory = directory.path().to_path_buf();
        let slow_link = link.clone();
        let slow = thread::spawn(move || {
            let store = store(&slow_directory, &slow_fixture);
            store.read(&slow_link, true).unwrap()
        });
        fixture.wait_for_gate();

        // A fast read commits v2 while v1 is still waiting.
        fixture.replace(METADATA_URL, metadata_json("2.0.0", "semantic").as_bytes());
        let fast = store(directory.path(), &fixture)
            .read(&target(), true)
            .unwrap();
        assert_eq!(fast.metadata.version, "2.0.0");

        fixture.open_gate();
        let slow = slow.join().unwrap();
        assert_eq!(
            slow.metadata.version, "2.0.0",
            "the slow v1 read returned a downgrade"
        );
        let on_disk = store(directory.path(), &fixture).cache_state(&target());
        assert_eq!(on_disk["repositoryVersion"], "2.0.0");
        assert_eq!(on_disk["sourcesLoaded"], true);
    }
}
