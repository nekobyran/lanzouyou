//! LZPMarket catalog client for the LanzouYOU core.
//!
//! This module owns the **directory** half of LZPMarket and the local cache that
//! keeps it usable offline. It is deliberately separate from
//! [`crate::lzpmarket`], which owns one *repository* (metadata, `sources.lzp`,
//! README).
//!
//! The directory is the same static document LanzouPlus reads: one GitHub file,
//! read whole, then paged locally.
//!
//! ```text
//! GET https://raw.githubusercontent.com/nekobyran/lanzouplus-market/main/market.json
//!   -> { schema, version, generatedAt,
//!        repositories: [ { githubUrl, repositoryName, title, publisherName,
//!                          description, version, versionMode, addedAt, status,
//!                          snapshotRevision, updatedAt } ] }
//! ```
//!
//! There is no `total`/`offset`/`limit` in that schema, so the reader takes the
//! whole array once and slices it locally. Every published row field is kept
//! intact in the cache and in the list answer, including the published link
//! spelling. Identity comparisons fold GitHub link case the way LanzouPlus
//! keys rows, and two rows are compared field by field so a new `version`
//! under an unchanged `snapshotRevision` is still a change.
//!
//! ## Automatic versus manual updates
//!
//! Settings live beside the directory (`catalog-settings.json`) and
//! `automaticUpdates` defaults to **true**:
//!
//! * automatic: a directory read refreshes the cache from the static document
//!   when it is missing or past its TTL, and applies the fresh snapshot;
//! * manual: the cached snapshot keeps being served even when the document
//!   moved. The fresh answer is reported as `updateAvailable` and the cache is
//!   replaced only by an explicit `apply_update`.
//!
//! A refresh that cannot complete never replaces a good cache: a body without
//! `repositories`, an unsupported `schema`, or an oversized read is an explicit
//! error that leaves the previous snapshot in place. Manual refresh and the
//! submission duplicate check bypass the HTTP cache with a no-cache header and
//! a unique query on the same static path.
//!
//! ## Submission
//!
//! A submission is always two steps against the service, and the first real
//! check is local:
//!
//! 1. `crate::lzpmarket::execute(Read { force: true })` — the repository is
//!    read and validated for real (metadata, `LZP1` sources, README);
//! 2. the repository name must carry the `lzpmarket-` prefix and must equal
//!    `metadata.name`;
//! 3. `POST /preflight` returns a `verificationCode`;
//! 4. the code is consumed immediately by `POST /repositories`.
//!
//! The verification code exists only in memory between those two calls. It is
//! never written to the cache, never logged, never returned in the response
//! JSON and never folded into any error message.

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use once_cell::sync::OnceCell;
use reqwest::{blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{CoreError, CoreResult};
use crate::library::{atomic_write, validate_absolute_path};

/// The deployed service that still issues preflight codes and accepts
/// submissions.
pub(crate) const SERVICE_ORIGIN: &str = "https://lanzoumarket.nkbr.cc";
/// The only host a POST may reach.
const SERVICE_HOST: &str = "lanzoumarket.nkbr.cc";
/// Submission route. The directory no longer has a GET route here.
pub(crate) const SUBMIT_ROUTE: &str = "/api/v1/repositories";
/// Documented preflight route.
pub(crate) const PREFLIGHT_ROUTE: &str = "/api/v1/repositories/preflight";
/// Submission repository-name prefix, matching the service gate.
pub(crate) const MARKET_PREFIX: &str = "lzpmarket-";

/// The one static directory document, shared with LanzouPlus.
pub(crate) const STATIC_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/nekobyran/lanzouplus-market/main/market.json";
/// Path half of the same document, used to admit the refresh query only.
const STATIC_CATALOG_PATH: &str = "/nekobyran/lanzouplus-market/main/market.json";
/// Query name the fresh read appends so no HTTP cache can answer it.
const REFRESH_QUERY: &str = "lzp-refresh";
/// Whole-document ceiling, matching the Plus client's 2 MiB read.
pub(crate) const CATALOG_READ_LIMIT: usize = 2 * 1024 * 1024;
/// Each submission answer stays within the previous response bound.
const RESPONSE_LIMIT: usize = 512 * 1024;
/// Bound for the serialized local snapshot: the parsed document plus its
/// envelope timestamps.
const MAX_DIRECTORY_BYTES: usize = 2 * CATALOG_READ_LIMIT;

/// Local paging bounds. These describe the cached array, not a service page.
pub(crate) const DEFAULT_LIMIT: u32 = 20;
pub(crate) const MAX_LIMIT: u32 = 100;
/// How long a directory snapshot is reused before it is refreshed again.
const CACHE_TTL_MS: u64 = 60 * 60 * 1000;

static CLIENT: OnceCell<Client> = OnceCell::new();
/// Keeps two forced reads in the same millisecond from sharing a URL.
static REFRESH_SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// Serializes local cache read-modify-write. Network I/O stays outside it.
static CACHE_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Action surface
// ---------------------------------------------------------------------------

/// One `op: "lzp_market_catalog"` request body: `command` deserializes into
/// this type, so the client nests it beside the existing `lzp_market` command.
#[derive(Clone, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum CatalogAction {
    /// Reads the directory: refreshes it when missing or stale, then pages it
    /// locally.
    List {
        storage_root: String,
        #[serde(default)]
        offset: u32,
        #[serde(default)]
        limit: u32,
    },
    /// Refreshes the cache from the static document and reports what changed.
    /// With `apply_update` the fresh directory replaces the cache; without it
    /// the cache is kept and the change is reported as `updateAvailable`.
    Update {
        storage_root: String,
        #[serde(default)]
        apply_update: bool,
    },
    /// Reads one repository row from the cache (and re-reads the static
    /// document first when `refresh` is set).
    Entry {
        storage_root: String,
        github_url: String,
        #[serde(default)]
        refresh: bool,
    },
    /// Reads the settings, or writes `automaticUpdates` when supplied.
    Settings {
        storage_root: String,
        #[serde(default)]
        automatic_updates: Option<bool>,
    },
    /// Local validation, preflight, then submission.
    Submit {
        storage_root: String,
        github_url: String,
    },
}

/// Dispatches one catalog action with the production transport and the real
/// local repository reader.
pub(crate) fn execute(action: CatalogAction) -> CoreResult<Value> {
    let transport: Box<dyn ServiceTransport> = Box::new(HttpTransport::shared()?);
    execute_with(action, transport, crate::lzpmarket::execute)
}

/// The same dispatch with an injected transport and local reader, so the
/// regression can run without the network or a real repository.
fn execute_with(
    action: CatalogAction,
    transport: Box<dyn ServiceTransport>,
    local_read: fn(crate::lzpmarket::LzpMarketAction) -> CoreResult<Value>,
) -> CoreResult<Value> {
    match action {
        CatalogAction::List {
            storage_root,
            offset,
            limit,
        } => {
            let store = CatalogStore::open(&storage_root, transport)?;
            store.list(offset, limit)
        }
        CatalogAction::Update {
            storage_root,
            apply_update,
        } => {
            let store = CatalogStore::open(&storage_root, transport)?;
            store.update(apply_update)
        }
        CatalogAction::Entry {
            storage_root,
            github_url,
            refresh,
        } => {
            let store = CatalogStore::open(&storage_root, transport)?;
            store.entry(&github_url, refresh)
        }
        CatalogAction::Settings {
            storage_root,
            automatic_updates,
        } => {
            let store = CatalogStore::open(&storage_root, transport)?;
            store.settings(automatic_updates)
        }
        CatalogAction::Submit {
            storage_root,
            github_url,
        } => {
            let store = CatalogStore::open(&storage_root, transport)?;
            store.submit(&github_url, local_read)
        }
    }
}

// ---------------------------------------------------------------------------
// Directory rows and the cached page
// ---------------------------------------------------------------------------

/// One directory row exactly as the static document publishes it. Every
/// published field is kept: the Dart catalog reads all of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CatalogRepository {
    pub(crate) github_url: String,
    #[serde(default)]
    pub(crate) repository_name: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) publisher_name: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) version: String,
    #[serde(default)]
    pub(crate) version_mode: String,
    #[serde(default)]
    pub(crate) added_at: String,
    #[serde(default)]
    pub(crate) snapshot_revision: i64,
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) updated_at: String,
}

/// The whole cached directory, in the order the static document publishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectorySnapshot {
    repositories: Vec<CatalogRepository>,
    /// Published document version, carried through from the static file.
    version: i64,
    /// Published `generatedAt` timestamp, carried through unchanged.
    generated_at: String,
    /// When the served rows were applied.
    fetched_at: u64,
    /// When the static document was last checked, applied or not.
    checked_at: u64,
    /// True when the last check saw a directory ahead of the served rows.
    update_available: bool,
}

/// Parses the complete static catalog document. The whole array arrives in one
/// read, so there is no page envelope to interpret and no `total` to trust.
fn parse_catalog(bytes: &[u8]) -> CoreResult<(Vec<CatalogRepository>, i64, String)> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| CoreError::parse("市场目录返回了无效数据"))?;
    let object = value
        .as_object()
        .ok_or_else(|| CoreError::parse("市场目录返回了无效数据"))?;
    if object.get("schema").and_then(Value::as_i64) != Some(1) {
        return Err(CoreError::parse("市场静态清单格式版本不受支持"));
    }
    let repositories = match object.get("repositories") {
        Some(Value::Array(items)) => items,
        _ => return Err(CoreError::parse("市场目录缺少 repositories 字段")),
    };
    let mut rows = Vec::with_capacity(repositories.len());
    for item in repositories {
        let mut row: CatalogRepository = serde_json::from_value(item.clone())
            .map_err(|_| CoreError::parse("市场目录记录格式无效"))?;
        if row.github_url.trim().is_empty() {
            return Err(CoreError::parse("市场目录记录缺少 githubUrl"));
        }
        // Keep the published spelling; only identity comparison folds case so
        // the row still matches this app's per-repository cache name.
        row.github_url = crate::lzpmarket::canonical_target(&row.github_url)
            .map_err(|_| CoreError::parse("市场目录记录链接无效"))?
            .canonical;
        rows.push(row);
    }
    let version = object.get("version").and_then(Value::as_i64).unwrap_or(0);
    let generated_at = object
        .get("generatedAt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok((rows, version, generated_at))
}

fn valid_catalog_response(bytes: &[u8]) -> CoreResult<()> {
    parse_catalog(bytes).map(|_| ())
}

fn public_catalog_status_error(status: reqwest::StatusCode) -> CoreError {
    service_error(status.as_u16(), &[])
}

fn public_catalog_size_error() -> CoreError {
    CoreError::new("market_response_too_large", "市场响应超过读取上限", false)
}

/// True when two rows describe the same catalog state. The static document
/// carries several fields the row presents, so every field is compared;
/// otherwise a new `version` under an unchanged `snapshotRevision` would look
/// like no change at all. The link differs only by case between spellings of
/// one repository, so that field is folded before the comparison.
fn same_row(left: &CatalogRepository, right: &CatalogRepository) -> bool {
    left.github_url.eq_ignore_ascii_case(&right.github_url)
        && left.repository_name == right.repository_name
        && left.title == right.title
        && left.publisher_name == right.publisher_name
        && left.description == right.description
        && left.version == right.version
        && left.version_mode == right.version_mode
        && left.added_at == right.added_at
        && left.snapshot_revision == right.snapshot_revision
        && left.status == right.status
        && left.updated_at == right.updated_at
}

/// A row identity for lookup: canonical GitHub link folded to lowercase. The
/// stored row keeps the published spelling, so this is used only to compare.
fn identity_key(url: &str) -> CoreResult<String> {
    Ok(crate::lzpmarket::canonical_target(url)?
        .canonical
        .to_lowercase())
}

/// The field-level difference between the cached and the freshly read
/// directory. Reports what moved without inventing a version or a hash.
fn directory_changes(current: &[CatalogRepository], fresh: &[CatalogRepository]) -> Value {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    for row in fresh {
        match current
            .iter()
            .find(|existing| existing.github_url.eq_ignore_ascii_case(&row.github_url))
        {
            None => added.push(row.github_url.clone()),
            Some(existing) if !same_row(existing, row) => {
                changed.push(row);
            }
            Some(_) => {}
        }
    }
    for row in current {
        if !fresh
            .iter()
            .any(|fresh_row| fresh_row.github_url.eq_ignore_ascii_case(&row.github_url))
        {
            removed.push(row.github_url.clone());
        }
    }
    json!({ "added": added, "removed": removed, "changed": changed })
}

fn changes_are_empty(changes: &Value) -> bool {
    ["added", "removed", "changed"].iter().all(|key| {
        changes
            .get(*key)
            .and_then(Value::as_array)
            .map(Vec::is_empty)
            .unwrap_or(true)
    })
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Catalog settings. Only `automaticUpdates` exists today; it defaults to true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogSettings {
    automatic_updates: bool,
}

impl Default for CatalogSettings {
    fn default() -> Self {
        Self {
            automatic_updates: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// One bounded service call. The production implementation is HTTPS-only and
/// reached through a redirect-disabled client; tests inject a fixture instead.
pub(crate) trait ServiceTransport: Send + Sync {
    /// `fresh` bypasses any HTTP cache; only the directory read sets it.
    fn get(&self, url: &str, limit: usize, fresh: bool) -> CoreResult<Vec<u8>>;
    fn post(&self, url: &str, body: &Value, limit: usize) -> CoreResult<Vec<u8>>;
}

struct HttpTransport {
    client: Client,
}

impl HttpTransport {
    fn shared() -> CoreResult<Self> {
        let client = CLIENT.get_or_try_init(|| {
            Client::builder()
                .use_rustls_tls()
                .http1_only()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(12))
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(CoreError::from_reqwest)
        })?;
        Ok(Self {
            client: client.clone(),
        })
    }

    fn send(
        &self,
        request: reqwest::blocking::RequestBuilder,
        limit: usize,
    ) -> CoreResult<Vec<u8>> {
        let mut response = request.send().map_err(CoreError::from_reqwest)?;
        let status = response.status();
        let body = read_bounded(&mut response, limit, "市场响应超过读取上限")?;
        if status.is_success() {
            return Ok(body);
        }
        Err(service_error(status.as_u16(), &body))
    }
}

/// One service error, carrying only the service's own `error.message`. The
/// verification code never appears in a request URL, a log line or this error.
fn service_error(status: u16, body: &[u8]) -> CoreError {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "资源市场操作失败".to_owned());
    let code = match status {
        400 => "market_rejected",
        403 => "market_forbidden",
        404 => "market_not_found",
        429 => "market_rate_limited",
        _ => "market_error",
    };
    CoreError::new(code, message, status == 429 || status >= 500)
}

/// A POST may only reach the deployed service host.
fn validate_service_url(url: &str) -> CoreResult<()> {
    let parsed = reqwest::Url::parse(url).map_err(|_| CoreError::invalid("市场服务地址无效"))?;
    if parsed.scheme() != "https"
        || parsed
            .host_str()
            .map(|host| host.eq_ignore_ascii_case(SERVICE_HOST))
            != Some(true)
    {
        return Err(CoreError::invalid("市场请求只能发往已部署的服务"));
    }
    Ok(())
}

/// A directory GET may only read the one static catalog document. A fresh read
/// adds this module's own cache-busting query, so the path is compared instead
/// of the whole URL.
fn validate_catalog_url(url: &str) -> CoreResult<()> {
    let parsed = reqwest::Url::parse(url).map_err(|_| CoreError::invalid("市场目录地址无效"))?;
    let host_ok = parsed
        .host_str()
        .map(|host| host.eq_ignore_ascii_case("raw.githubusercontent.com"))
        == Some(true);
    let mut query = parsed.query_pairs().map(|(key, _)| key.into_owned());
    let query_ok = match (query.next(), query.next()) {
        (None, _) => true,
        (Some(key), None) => key == REFRESH_QUERY,
        _ => false,
    };
    if parsed.scheme() != "https" || !host_ok || parsed.path() != STATIC_CATALOG_PATH || !query_ok {
        return Err(CoreError::invalid("市场目录只能读取静态清单"));
    }
    Ok(())
}

impl ServiceTransport for HttpTransport {
    fn get(&self, url: &str, limit: usize, fresh: bool) -> CoreResult<Vec<u8>> {
        validate_catalog_url(url)?;
        crate::github_public_transport::get(
            url,
            limit,
            fresh,
            &valid_catalog_response,
            public_catalog_status_error,
            public_catalog_size_error,
            None,
        )
    }

    fn post(&self, url: &str, body: &Value, limit: usize) -> CoreResult<Vec<u8>> {
        validate_service_url(url)?;
        let request = self
            .client
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(body);
        self.send(request, limit)
    }
}

fn read_bounded(reader: &mut impl Read, limit: usize, message: &str) -> CoreResult<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let count = reader.read(&mut buffer).map_err(CoreError::io)?;
        if count == 0 {
            break;
        }
        if bytes.len() + count > limit {
            return Err(CoreError::new("market_response_too_large", message, false));
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(bytes)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn fresh_enough(checked_at: u64) -> bool {
    now_ms().saturating_sub(checked_at) < CACHE_TTL_MS
}

/// The static document plus a cache-busting query. The query is this module's
/// own marker, so it never collides with a service parameter name.
fn fresh_catalog_url() -> String {
    let stamp = now_ms();
    let sequence = REFRESH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{STATIC_CATALOG_URL}?{REFRESH_QUERY}={stamp}-{sequence}")
}

// ---------------------------------------------------------------------------
// The local directory store
// ---------------------------------------------------------------------------

/// Owns one storage root and reads the service through one transport.
pub(crate) struct CatalogStore {
    directory: PathBuf,
    transport: Box<dyn ServiceTransport>,
}

impl CatalogStore {
    pub(crate) fn open(
        storage_root: &str,
        transport: Box<dyn ServiceTransport>,
    ) -> CoreResult<Self> {
        let directory = validate_absolute_path(Path::new(storage_root), "市场目录缓存")?;
        Ok(Self {
            directory,
            transport,
        })
    }

    fn cache_path(&self) -> PathBuf {
        // A distinct file means the retired service-derived directory cache is
        // never mistaken for a fresh static snapshot after this switch.
        self.directory.join("catalog-static.json")
    }

    fn settings_path(&self) -> PathBuf {
        self.directory.join("catalog-settings.json")
    }

    fn load(&self) -> CoreResult<DirectorySnapshot> {
        let path = self.cache_path();
        if !path.is_file() {
            return Ok(DirectorySnapshot {
                repositories: Vec::new(),
                version: 0,
                generated_at: String::new(),
                fetched_at: 0,
                checked_at: 0,
                update_available: false,
            });
        }
        let metadata = std::fs::metadata(&path).map_err(CoreError::io)?;
        if metadata.len() as usize > MAX_DIRECTORY_BYTES {
            return Err(CoreError::invalid("市场目录缓存超过容量上限"));
        }
        let bytes = std::fs::read(&path).map_err(CoreError::io)?;
        serde_json::from_slice::<DirectorySnapshot>(&bytes)
            .map_err(|_| CoreError::parse("市场目录缓存损坏"))
    }

    fn persist(&self, snapshot: &DirectorySnapshot) -> CoreResult<()> {
        let bytes = serde_json::to_vec(snapshot)
            .map_err(|_| CoreError::new("internal_error", "市场目录缓存序列化失败", false))?;
        if bytes.len() > MAX_DIRECTORY_BYTES {
            return Err(CoreError::invalid("市场目录缓存超过容量上限"));
        }
        atomic_write(&self.cache_path(), &bytes, false)
    }

    fn load_settings(&self) -> CoreResult<CatalogSettings> {
        let path = self.settings_path();
        if !path.is_file() {
            return Ok(CatalogSettings::default());
        }
        let bytes = std::fs::read(&path).map_err(CoreError::io)?;
        serde_json::from_slice::<CatalogSettings>(&bytes)
            .map_err(|_| CoreError::parse("市场目录设置损坏"))
    }

    fn save_settings(&self, settings: &CatalogSettings) -> CoreResult<()> {
        let bytes = serde_json::to_vec(settings)
            .map_err(|_| CoreError::new("internal_error", "市场目录设置序列化失败", false))?;
        atomic_write(&self.settings_path(), &bytes, false)
    }

    /// Reads the whole static catalog in one bounded GET.
    ///
    /// The document carries no page envelope, so there is nothing to walk: one
    /// read yields every row, and a body without `repositories` is an error
    /// that leaves the previous snapshot in place. `force` adds a no-cache
    /// header and a unique query, which is what a manual update and a
    /// submission duplicate check need.
    fn fetch_directory(&self, force: bool) -> CoreResult<DirectorySnapshot> {
        let address = if force {
            fresh_catalog_url()
        } else {
            STATIC_CATALOG_URL.to_owned()
        };
        let bytes = self.transport.get(&address, CATALOG_READ_LIMIT, force)?;
        let (rows, version, generated_at) = parse_catalog(&bytes)?;
        let stamp = now_ms();
        Ok(DirectorySnapshot {
            repositories: rows,
            version,
            generated_at,
            fetched_at: stamp,
            checked_at: stamp,
            update_available: false,
        })
    }

    /// Writes one snapshot under the cache lock, so the read-modify-write of the
    /// local cache stays short and network I/O never holds it.
    fn write_snapshot(&self, snapshot: &DirectorySnapshot) -> CoreResult<()> {
        let _guard = CACHE_LOCK.lock().map_err(|_| cache_lock_error())?;
        self.persist(snapshot)
    }

    /// Refreshes the cache when it has never been written or the last check is
    /// past its TTL, then reports what moved.
    ///
    /// Network I/O happens outside the cache lock. Automatic mode applies the
    /// fresh rows; manual mode keeps the served rows and records the check, so a
    /// later read inside the TTL neither repeats the network call nor loses the
    /// `updateAvailable` signal. A refresh failure with a usable cache degrades
    /// to that cache with an explicit `refreshError` instead of failing the read.
    fn refresh_if_due(
        &self,
        cached: &DirectorySnapshot,
        settings: &CatalogSettings,
    ) -> (DirectorySnapshot, Option<&'static str>) {
        // A written snapshot is a valid cache even when the catalog is empty,
        // so the check relies on the write time, not on the row count.
        let has_cache = cached.fetched_at > 0;
        if has_cache && fresh_enough(cached.checked_at) {
            return (cached.clone(), None);
        }
        let fresh = match self.fetch_directory(false) {
            Ok(fresh) => fresh,
            Err(error) => return (cached.clone(), Some(error.code)),
        };
        let changes = directory_changes(&cached.repositories, &fresh.repositories);
        let update_available = !changes_are_empty(&changes);
        // Manual mode keeps its rows; the first read has nothing to keep, so it
        // always adopts what the document just returned.
        let served = if settings.automatic_updates || !has_cache {
            fresh
        } else {
            DirectorySnapshot {
                repositories: cached.repositories.clone(),
                version: cached.version,
                generated_at: cached.generated_at.clone(),
                fetched_at: cached.fetched_at,
                checked_at: fresh.fetched_at,
                update_available,
            }
        };
        match self.write_snapshot(&served) {
            Ok(()) => (served, None),
            Err(_) => (served, Some("market_cache_write_failed")),
        }
    }

    /// Directory read. It refreshes from the static document when the cache is
    /// missing or past its TTL, so a first run still gets the market and an
    /// offline run keeps serving the last good snapshot.
    pub(crate) fn list(&self, offset: u32, limit: u32) -> CoreResult<Value> {
        let offset = offset as usize;
        let limit = if limit == 0 { DEFAULT_LIMIT } else { limit };
        if limit > MAX_LIMIT {
            return Err(CoreError::invalid(format!(
                "limit 必须在 1 到 {MAX_LIMIT} 之间"
            )));
        }
        let (cached, settings) = {
            let _guard = CACHE_LOCK.lock().map_err(|_| cache_lock_error())?;
            (self.load()?, self.load_settings()?)
        };
        let (served, refresh_error) = self.refresh_if_due(&cached, &settings);
        let start = offset.min(served.repositories.len());
        let end = start
            .saturating_add(limit as usize)
            .min(served.repositories.len());
        let page = &served.repositories[start..end];
        Ok(json!({
            "repositories": page,
            "total": served.repositories.len(),
            "offset": start,
            "limit": limit,
            "version": served.version,
            "generatedAt": served.generated_at.as_str(),
            "cached": served.fetched_at > 0,
            "stale": !fresh_enough(served.checked_at),
            "updateAvailable": served.update_available,
            "refreshError": refresh_error,
            "fetchedAt": served.fetched_at,
            "checkedAt": served.checked_at,
            "automaticUpdates": settings.automatic_updates,
        }))
    }

    /// Refreshes from the static document and either applies or merely reports
    /// the change. Manual mode keeps the served rows until `apply_update`.
    pub(crate) fn update(&self, apply_update: bool) -> CoreResult<Value> {
        let settings = self.load_settings()?;
        let current = {
            let _guard = CACHE_LOCK.lock().map_err(|_| cache_lock_error())?;
            self.load()?
        };
        let fresh = self.fetch_directory(true)?;
        let changes = directory_changes(&current.repositories, &fresh.repositories);
        let update_available = !changes_are_empty(&changes);
        let apply = apply_update || settings.automatic_updates;
        let stored = if apply {
            fresh
        } else {
            DirectorySnapshot {
                repositories: current.repositories,
                version: current.version,
                generated_at: current.generated_at,
                fetched_at: current.fetched_at,
                checked_at: fresh.fetched_at,
                update_available,
            }
        };
        self.write_snapshot(&stored)?;
        Ok(json!({
            "applied": apply,
            "updateAvailable": update_available,
            "automaticUpdates": settings.automatic_updates,
            "changes": changes,
            "total": stored.repositories.len(),
            "version": stored.version,
            "generatedAt": stored.generated_at,
            "fetchedAt": stored.fetched_at,
            "checkedAt": stored.checked_at,
        }))
    }

    /// Reads one repository row, optionally re-reading the document first.
    pub(crate) fn entry(&self, github_url: &str, refresh: bool) -> CoreResult<Value> {
        let canonical = crate::lzpmarket::canonical_target(github_url)?.canonical;
        let key = canonical.to_lowercase();
        if refresh {
            let fresh = self.fetch_directory(true)?;
            self.write_snapshot(&fresh)?;
        }
        let _guard = CACHE_LOCK.lock().map_err(|_| cache_lock_error())?;
        let snapshot = self.load()?;
        match snapshot
            .repositories
            .iter()
            .find(|row| identity_key(&row.github_url).is_ok_and(|row_key| row_key == key))
        {
            Some(row) => Ok(json!({
                "found": true,
                "cached": true,
                "repository": row,
                "fetchedAt": snapshot.fetched_at,
            })),
            None => Ok(json!({
                "found": false,
                "cached": !snapshot.repositories.is_empty(),
                "githubUrl": canonical,
                "fetchedAt": snapshot.fetched_at,
            })),
        }
    }

    /// Reads or writes the catalog settings.
    pub(crate) fn settings(&self, automatic_updates: Option<bool>) -> CoreResult<Value> {
        let _guard = CACHE_LOCK.lock().map_err(|_| cache_lock_error())?;
        let mut settings = self.load_settings()?;
        if let Some(value) = automatic_updates {
            settings.automatic_updates = value;
            self.save_settings(&settings)?;
        }
        Ok(json!({ "automaticUpdates": settings.automatic_updates }))
    }

    /// Local validation, preflight, then submission.
    ///
    /// The verification code lives only between the two calls below: it is
    /// never persisted, never returned and never folded into an error message.
    pub(crate) fn submit(
        &self,
        github_url: &str,
        local_read: fn(crate::lzpmarket::LzpMarketAction) -> CoreResult<Value>,
    ) -> CoreResult<Value> {
        let canonical = crate::lzpmarket::canonical_target(github_url)?.canonical;
        let repo = repo_name(&canonical)?;
        if !repo.to_ascii_lowercase().starts_with(MARKET_PREFIX) {
            return Err(CoreError::invalid("市场提交要求仓库名称以 lzpmarket- 开头"));
        }

        // Step 1: a real local read and validation, before any service call.
        let storage_root = self.directory.to_string_lossy().into_owned();
        let validated = local_read(crate::lzpmarket::LzpMarketAction::Read {
            storage_root,
            url: canonical.clone(),
            force: true,
        })?;
        let metadata_name = validated
            .get("metadata")
            .and_then(|metadata| metadata.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if metadata_name.is_empty() || !metadata_name.eq_ignore_ascii_case(&repo) {
            return Err(CoreError::parse("仓库目录名称与 metadata.name 不一致"));
        }

        // Step 2: preflight issues a single-use code bound to this URL.
        let preflight_url = format!("{SERVICE_ORIGIN}{PREFLIGHT_ROUTE}");
        let preflight_bytes = self.transport.post(
            &preflight_url,
            &json!({ "githubUrl": canonical }),
            RESPONSE_LIMIT,
        )?;
        let code = preflight_code(&preflight_bytes)?;

        // Step 3: the code is consumed immediately and held only in memory.
        let submit_url = format!("{SERVICE_ORIGIN}{SUBMIT_ROUTE}");
        let submit_bytes = self.transport.post(
            &submit_url,
            &json!({ "githubUrl": canonical, "verificationCode": code }),
            RESPONSE_LIMIT,
        )?;
        let answer: Value = serde_json::from_slice(&submit_bytes)
            .map_err(|_| CoreError::parse("市场提交返回了无效数据"))?;

        // A successful submission re-reads the directory so the cache carries
        // the service's own revision and status instead of any invented value.
        let refreshed = self.fetch_directory(true)?;
        self.write_snapshot(&refreshed)?;

        let status = answer
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let added_at = answer
            .get("addedAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let created = answer
            .get("created")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // The response is built from an explicit field list: the verification
        // code cannot travel back to the caller even if the service echoes it.
        Ok(json!({
            "githubUrl": canonical,
            "created": created,
            "status": status,
            "addedAt": added_at,
            "name": metadata_name,
            "updateAvailable": false,
        }))
    }
}

fn cache_lock_error() -> CoreError {
    CoreError::new("internal_error", "市场目录缓存锁已损坏", false)
}

/// The `<repo>` segment of a canonical `https://github.com/<owner>/<repo>` link.
fn repo_name(canonical: &str) -> CoreResult<String> {
    canonical
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| CoreError::invalid("市场提交链接无效"))
}

/// Pulls `verificationCode` out of one preflight answer. The returned value is
/// only ever used as the next request's transient body field.
fn preflight_code(bytes: &[u8]) -> CoreResult<String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| CoreError::parse("市场预检返回了无效数据"))?;
    value
        .get("verificationCode")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| CoreError::new("market_preflight_failed", "市场预检未返回检测码", false))
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_public_catalog_response_uses_real_catalog_parser() {
        assert!(super::valid_catalog_response(b"<html>error</html>").is_err());
        assert!(super::valid_catalog_response(br#"{"schema":2,"repositories":[]}"#).is_err());
        assert!(super::valid_catalog_response(br#"{"schema":1,"repositories":[{}]}"#).is_err());
        assert!(super::valid_catalog_response(br#"{"schema":1,"repositories":[]}"#).is_ok());
    }

    use super::*;
    use std::{cell::RefCell, collections::VecDeque, sync::Arc};

    thread_local! {
        /// Records the exact call order across the local read and the two
        /// service calls, so the submission contract is asserted, not assumed.
        static SEQUENCE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    fn record(step: &str) {
        SEQUENCE.with(|sequence| sequence.borrow_mut().push(step.to_owned()));
    }

    fn sequence() -> Vec<String> {
        SEQUENCE.with(|sequence| sequence.borrow().clone())
    }

    struct MockTransport {
        gets: Mutex<VecDeque<CoreResult<Vec<u8>>>>,
        posts: Mutex<VecDeque<CoreResult<Vec<u8>>>>,
        /// Every GET with the byte ceiling it was given, so the static read
        /// contract (one exact URL, 2 MiB) is asserted rather than assumed.
        seen_get_calls: Mutex<Vec<(String, usize)>>,
        seen_posts: Mutex<Vec<(String, Value)>>,
    }

    impl MockTransport {
        fn new(gets: Vec<CoreResult<Vec<u8>>>, posts: Vec<CoreResult<Vec<u8>>>) -> Self {
            Self {
                gets: Mutex::new(gets.into()),
                posts: Mutex::new(posts.into()),
                seen_get_calls: Mutex::new(Vec::new()),
                seen_posts: Mutex::new(Vec::new()),
            }
        }
    }

    /// A shared handle so the same mock can be handed to a store and still
    /// inspected by the test afterwards.
    impl ServiceTransport for Arc<MockTransport> {
        fn get(&self, url: &str, limit: usize, fresh: bool) -> CoreResult<Vec<u8>> {
            (**self).get(url, limit, fresh)
        }

        fn post(&self, url: &str, body: &Value, limit: usize) -> CoreResult<Vec<u8>> {
            (**self).post(url, body, limit)
        }
    }

    impl ServiceTransport for MockTransport {
        fn get(&self, url: &str, limit: usize, _fresh: bool) -> CoreResult<Vec<u8>> {
            record("get");
            self.seen_get_calls
                .lock()
                .unwrap()
                .push((url.to_owned(), limit));
            self.gets
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(CoreError::remote("没有更多 mock 响应", false)))
        }

        fn post(&self, url: &str, body: &Value, _limit: usize) -> CoreResult<Vec<u8>> {
            record(if url.ends_with(PREFLIGHT_ROUTE) {
                "preflight"
            } else {
                "submit"
            });
            self.seen_posts
                .lock()
                .unwrap()
                .push((url.to_owned(), body.clone()));
            self.posts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(CoreError::remote("没有更多 mock 响应", false)))
        }
    }

    /// One complete static catalog, exactly the fields the GitHub document
    /// publishes. There is no `total`/`offset`/`limit` in this document.
    fn static_catalog_json(version: i64, rows: Value) -> Vec<u8> {
        json!({
            "schema": 1,
            "version": version,
            "generatedAt": "2026-10-25T15:58:22Z",
            "repositories": rows,
        })
        .to_string()
        .into_bytes()
    }

    fn row(url: &str, revision: i64, status: &str) -> Value {
        json!({
            "githubUrl": url,
            "repositoryName": repository_name(url),
            "title": "标题",
            "publisherName": "nekobyran",
            "description": "简介",
            "version": "1.0.0",
            "versionMode": "semantic",
            "addedAt": "2026-10-16T00:00:00Z",
            "snapshotRevision": revision,
            "status": status,
            "updatedAt": "2026-10-16T01:00:00Z",
        })
    }

    fn repository_name(url: &str) -> &str {
        url.rsplit('/').next().unwrap_or_default()
    }

    /// A row with a distinct value in every published field, used to prove the
    /// full field list survives parsing, the cache and the list answer.
    fn full_row(url: &str) -> Value {
        json!({
            "githubUrl": url,
            "repositoryName": "lzpmarket-full",
            "title": "完整标题",
            "publisherName": "完整作者",
            "description": "完整简介",
            "version": "2.3.4",
            "versionMode": "semantic",
            "addedAt": "2026-10-20T00:00:00Z",
            "snapshotRevision": 13,
            "status": "published",
            "updatedAt": "2026-10-25T15:58:22Z",
        })
    }

    fn temporary_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    /// The POST calls one store recorded, so the routes and the exact bodies
    /// sent are asserted instead of assumed.
    fn transport_posts(mock: &Arc<MockTransport>) -> Vec<(String, Value)> {
        mock.seen_posts.lock().unwrap().clone()
    }

    fn read_cache(root: &Path) -> String {
        std::fs::read_to_string(root.join("catalog-static.json")).unwrap_or_default()
    }

    /// True when the URL is the static document, with or without this module's
    /// own refresh query. A retired service directory URL never matches.
    fn is_static_catalog_url(url: &str) -> bool {
        let base = STATIC_CATALOG_URL;
        url.strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(&format!("?{REFRESH_QUERY}=")))
    }

    #[test]
    fn test_list_reads_the_exact_static_url_once_and_pages_locally() {
        // The whole GitHub document arrives in one read; local paging never
        // performs a second GET and never touches the retired service route.
        let body = static_catalog_json(
            3,
            json!([
                row("https://github.com/o/lzpmarket-a", 4, "published"),
                row("https://github.com/o/lzpmarket-b", 7, "stale"),
                row("https://github.com/o/lzpmarket-c", 9, "published"),
            ]),
        );
        let directory = temporary_root();
        let mock = Arc::new(MockTransport::new(vec![Ok(body)], vec![]));
        let store = CatalogStore::open(
            &directory.path().to_string_lossy(),
            Box::new(Arc::clone(&mock)),
        )
        .unwrap();

        let first = store.list(0, 2).unwrap();
        assert_eq!(first["total"], 3);
        assert_eq!(first["offset"], 0);
        assert_eq!(first["limit"], 2);
        assert_eq!(first["repositories"].as_array().unwrap().len(), 2);
        assert_eq!(first["version"], 3);
        assert_eq!(first["generatedAt"], "2026-10-25T15:58:22Z");

        let second = store.list(2, 2).unwrap();
        assert_eq!(second["repositories"].as_array().unwrap().len(), 1);
        assert_eq!(
            second["repositories"][0]["githubUrl"],
            "https://github.com/o/lzpmarket-c"
        );

        let calls = mock.seen_get_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "local paging must not re-read the catalog");
        // The automatic TTL read uses the plain address; only a manual refresh
        // adds the cache-busting query.
        assert_eq!(calls[0].0, STATIC_CATALOG_URL);
        assert_eq!(calls[0].1, CATALOG_READ_LIMIT);
        assert!(!calls[0].0.contains("/api/v1/repositories"));
    }

    #[test]
    fn test_a_forced_read_bypasses_the_http_cache_on_the_static_path() {
        let body = static_catalog_json(
            1,
            json!([row("https://github.com/o/lzpmarket-a", 1, "published")]),
        );
        let directory = temporary_root();
        let mock = Arc::new(MockTransport::new(vec![Ok(body)], vec![]));
        let store = CatalogStore::open(
            &directory.path().to_string_lossy(),
            Box::new(Arc::clone(&mock)),
        )
        .unwrap();

        // `update` is a manual refresh, so it must not accept a cached answer.
        store.update(true).unwrap();
        let calls = mock.seen_get_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert!(calls[0]
            .0
            .starts_with(&format!("{STATIC_CATALOG_URL}?{REFRESH_QUERY}=")));
        assert_eq!(calls[0].1, CATALOG_READ_LIMIT);
        assert!(validate_catalog_url(&calls[0].0).is_ok());
    }

    #[test]
    fn test_a_retired_service_cache_file_is_never_read() {
        let directory = temporary_root();
        let root = directory.path();
        // A leftover snapshot in the retired shape must not be treated as fresh.
        std::fs::write(
            root.join("catalog.json"),
            br#"{"repositories":[{"githubUrl":"https://github.com/o/old","snapshotRevision":1,"status":"published"}],"total":1,"fetchedAt":1,"checkedAt":1,"updateAvailable":false}"#,
        )
        .unwrap();
        let body = static_catalog_json(
            1,
            json!([row("https://github.com/o/lzpmarket-new", 2, "published")]),
        );
        let mock = Arc::new(MockTransport::new(vec![Ok(body)], vec![]));
        let store =
            CatalogStore::open(&root.to_string_lossy(), Box::new(Arc::clone(&mock))).unwrap();

        let listed = store.list(0, 20).unwrap();
        assert_eq!(listed["total"], 1);
        assert_eq!(
            listed["repositories"][0]["githubUrl"],
            "https://github.com/o/lzpmarket-new"
        );
        // The static file was read because the new cache name was absent.
        assert_eq!(mock.seen_get_calls.lock().unwrap().len(), 1);
        assert!(root.join("catalog-static.json").is_file());
    }

    #[test]
    fn test_static_row_keeps_every_published_field() {
        let body = static_catalog_json(7, json!([full_row("https://github.com/o/lzpmarket-full")]));
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let mock = Arc::new(MockTransport::new(vec![Ok(body)], vec![]));
        let store = CatalogStore::open(&root, Box::new(Arc::clone(&mock))).unwrap();

        let listed = store.list(0, 30).unwrap();
        let row = &listed["repositories"][0];
        assert_eq!(row["githubUrl"], "https://github.com/o/lzpmarket-full");
        assert_eq!(row["repositoryName"], "lzpmarket-full");
        assert_eq!(row["title"], "完整标题");
        assert_eq!(row["publisherName"], "完整作者");
        assert_eq!(row["description"], "完整简介");
        assert_eq!(row["version"], "2.3.4");
        assert_eq!(row["versionMode"], "semantic");
        assert_eq!(row["addedAt"], "2026-10-20T00:00:00Z");
        assert_eq!(row["snapshotRevision"], 13);
        assert_eq!(row["status"], "published");
        assert_eq!(row["updatedAt"], "2026-10-25T15:58:22Z");

        // The same fields are what the cache holds for a later offline read.
        let cache = read_cache(Path::new(&root));
        for field in [
            "\"repositoryName\":\"lzpmarket-full\"",
            "\"title\":\"完整标题\"",
            "\"publisherName\":\"完整作者\"",
            "\"description\":\"完整简介\"",
            "\"version\":\"2.3.4\"",
            "\"versionMode\":\"semantic\"",
            "\"snapshotRevision\":13",
        ] {
            assert!(cache.contains(field), "cache must keep {field}: {cache}");
        }
    }

    #[test]
    fn test_static_catalog_with_an_unsupported_schema_is_rejected() {
        let body = json!({
            "schema": 2,
            "version": 9,
            "generatedAt": "2026-10-25T15:58:22Z",
            "repositories": [full_row("https://github.com/o/lzpmarket-a")],
        })
        .to_string()
        .into_bytes();
        let directory = temporary_root();
        let store = CatalogStore::open(
            &directory.path().to_string_lossy(),
            Box::new(MockTransport::new(vec![Ok(body)], vec![])),
        )
        .unwrap();

        let error = store.update(true).unwrap_err();
        assert_eq!(error.code, "parse_error");
    }

    #[test]
    fn test_automatic_updates_replace_the_cache_and_manual_updates_do_not() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let first = static_catalog_json(
            1,
            json!([row("https://github.com/o/lzpmarket-a", 4, "published")]),
        );
        let moved = static_catalog_json(
            2,
            json!([row("https://github.com/o/lzpmarket-a", 9, "published")]),
        );
        let mock = Arc::new(MockTransport::new(
            vec![Ok(first), Ok(moved.clone()), Ok(moved)],
            vec![],
        ));
        let store = CatalogStore::open(&root, Box::new(Arc::clone(&mock))).unwrap();

        // Automatic (the default) applies the refresh.
        assert_eq!(store.update(false).unwrap()["applied"], true);
        assert_eq!(
            store.list(0, 20).unwrap()["repositories"][0]["snapshotRevision"],
            4
        );

        // Turning automatic updates off makes the same refresh keep the cache.
        assert_eq!(
            store.settings(Some(false)).unwrap()["automaticUpdates"],
            false
        );
        let reported = store.update(false).unwrap();
        assert_eq!(reported["applied"], false);
        assert_eq!(reported["updateAvailable"], true);
        assert_eq!(reported["changes"]["changed"][0]["snapshotRevision"], 9);
        assert_eq!(
            reported["changes"]["changed"][0]["repositoryName"],
            "lzpmarket-a"
        );
        // The old rows are still served and the pending update is reported.
        let served = store.list(0, 20).unwrap();
        assert_eq!(served["repositories"][0]["snapshotRevision"], 4);
        assert_eq!(served["updateAvailable"], true);
        // The manual check is remembered, so a second read inside the TTL neither
        // repeats the network call nor drops the pending update.
        assert_eq!(store.list(0, 20).unwrap()["updateAvailable"], true);

        // An explicit apply replaces it even while manual mode is on.
        let applied = store.update(true).unwrap();
        assert_eq!(applied["applied"], true);
        assert_eq!(applied["updateAvailable"], true);
        let served = store.list(0, 20).unwrap();
        assert_eq!(served["repositories"][0]["snapshotRevision"], 9);
        assert_eq!(served["updateAvailable"], false);

        // Exactly three catalog reads ran: the first refresh, the manual check
        // and the explicit apply. Every read in between was served from the
        // cache inside its TTL, so the pending-update signal never cost a call.
        assert_eq!(mock.seen_get_calls.lock().unwrap().len(), 3);

        // Settings survive a reopen, so manual mode is durable.
        let reopened =
            CatalogStore::open(&root, Box::new(MockTransport::new(vec![], vec![]))).unwrap();
        assert_eq!(reopened.settings(None).unwrap()["automaticUpdates"], false);
    }

    #[test]
    fn test_same_revision_with_a_new_status_is_not_reported_as_unchanged() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let store = CatalogStore::open(
            &root,
            Box::new(MockTransport::new(
                vec![
                    Ok(static_catalog_json(
                        1,
                        json!([row("https://github.com/o/lzpmarket-a", 5, "published")]),
                    )),
                    Ok(static_catalog_json(
                        2,
                        json!([row("https://github.com/o/lzpmarket-a", 5, "stale")]),
                    )),
                ],
                vec![],
            )),
        )
        .unwrap();

        assert_eq!(store.update(true).unwrap()["updateAvailable"], true);
        let reported = store.update(false).unwrap();
        assert_eq!(reported["applied"], true);
        assert_eq!(reported["updateAvailable"], true);
        let changed = &reported["changes"]["changed"][0];
        assert_eq!(changed["snapshotRevision"], 5);
        assert_eq!(changed["status"], "stale");
        assert_eq!(changed["title"], "标题");
    }

    #[test]
    fn test_unchanged_directory_reports_no_update() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let body = static_catalog_json(
            4,
            json!([row("https://github.com/o/lzpmarket-a", 5, "published")]),
        );
        let store = CatalogStore::open(
            &root,
            Box::new(MockTransport::new(vec![Ok(body.clone()), Ok(body)], vec![])),
        )
        .unwrap();
        assert_eq!(store.update(true).unwrap()["updateAvailable"], true);
        assert_eq!(store.update(false).unwrap()["updateAvailable"], false);
    }

    #[test]
    fn test_a_new_version_under_the_same_revision_is_a_real_change() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let mut before = row("https://github.com/o/lzpmarket-a", 6, "published");
        let mut after = before.clone();
        after["version"] = json!("1.1.0");
        before["version"] = json!("1.0.0");
        let mock = Arc::new(MockTransport::new(
            vec![
                Ok(static_catalog_json(1, json!([before]))),
                Ok(static_catalog_json(1, json!([after]))),
            ],
            vec![],
        ));
        let store = CatalogStore::open(&root, Box::new(Arc::clone(&mock))).unwrap();

        assert_eq!(store.update(true).unwrap()["updateAvailable"], true);
        let reported = store.update(false).unwrap();
        assert_eq!(
            reported["updateAvailable"], true,
            "a version bump alone must be reported as a change"
        );
        let changed = &reported["changes"]["changed"][0];
        assert_eq!(changed["snapshotRevision"], 6);
        assert_eq!(changed["version"], "1.1.0");
        assert_eq!(changed["versionMode"], "semantic");
        assert_eq!(changed["title"], "标题");
    }

    #[test]
    fn test_row_keeps_published_case_while_identity_folds_case_and_dot_git() {
        let body = static_catalog_json(
            1,
            json!([row(
                "https://github.com/NekoByran/MyRepo.git",
                2,
                "published"
            )]),
        );
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let store = CatalogStore::open(&root, Box::new(MockTransport::new(vec![Ok(body)], vec![])))
            .unwrap();

        let listed = store.list(0, 20).unwrap();
        // The row keeps the published owner/repository spelling; only the
        // `.git` suffix the canonicalizer strips is gone.
        assert_eq!(
            listed["repositories"][0]["githubUrl"],
            "https://github.com/NekoByran/MyRepo"
        );
        // The same identity answers an entry lookup written in any case form.
        let found = store
            .entry("https://github.com/NEKOBYRAN/MyRepo", false)
            .unwrap();
        assert_eq!(found["found"], true);
        assert_eq!(
            found["repository"]["githubUrl"],
            "https://github.com/NekoByran/MyRepo"
        );
    }

    #[test]
    fn test_submission_reads_locally_then_preflights_then_submits_without_keeping_the_code() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        SEQUENCE.with(|sequence| sequence.borrow_mut().clear());

        let preflight = json!({
            "verificationCode": "code-that-must-not-be-persisted-9f2c",
            "githubUrl": "https://github.com/o/lzpmarket-demo",
        })
        .to_string()
        .into_bytes();
        let accepted = json!({
            "githubUrl": "https://github.com/o/lzpmarket-demo",
            "created": true,
            "status": "published",
            "addedAt": "2026-10-16T02:00:00Z",
        })
        .to_string()
        .into_bytes();
        let refreshed = static_catalog_json(
            5,
            json!([row("https://github.com/o/lzpmarket-demo", 1, "published")]),
        );
        let mock = Arc::new(MockTransport::new(
            vec![Ok(refreshed)],
            vec![Ok(preflight), Ok(accepted)],
        ));
        let store = CatalogStore::open(&root, Box::new(Arc::clone(&mock))).unwrap();

        let answer = store
            .submit("https://github.com/o/lzpmarket-demo", local_read_fixture)
            .unwrap();

        // The local read ran first, before either service call.
        assert_eq!(
            sequence(),
            vec![
                "local".to_owned(),
                "preflight".to_owned(),
                "submit".to_owned(),
                "get".to_owned()
            ]
        );
        assert_eq!(answer["githubUrl"], "https://github.com/o/lzpmarket-demo");
        assert_eq!(answer["created"], true);
        assert_eq!(answer["status"], "published");

        // The two POSTs went to the documented routes, in order, and the GET
        // re-read the static catalog.
        let posts = transport_posts(&mock);
        assert_eq!(posts.len(), 2);
        assert!(posts[0].0.ends_with(PREFLIGHT_ROUTE));
        assert_eq!(posts[1].0, format!("{SERVICE_ORIGIN}{SUBMIT_ROUTE}"));
        assert_eq!(
            posts[1].1["verificationCode"],
            "code-that-must-not-be-persisted-9f2c"
        );
        let gets = mock.seen_get_calls.lock().unwrap().clone();
        assert_eq!(gets.len(), 1);
        assert!(is_static_catalog_url(&gets[0].0), "{}", gets[0].0);

        // The verification code is not in the answer and not on disk anywhere.
        let serialized = answer.to_string();
        assert!(!serialized.contains("code-that-must-not-be-persisted-9f2c"));
        let cache = read_cache(Path::new(&root));
        assert!(!cache.contains("code-that-must-not-be-persisted-9f2c"));
        assert!(cache.contains("lzpmarket-demo"));
        let mut files = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(files, vec!["catalog-static.json".to_owned()]);
    }

    #[test]
    fn test_submission_rejects_a_wrong_prefix_before_any_service_call() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        SEQUENCE.with(|sequence| sequence.borrow_mut().clear());
        let store =
            CatalogStore::open(&root, Box::new(MockTransport::new(vec![], vec![]))).unwrap();

        let error = store
            .submit("https://github.com/o/NotAPrefixedRepo", local_read_fixture)
            .unwrap_err();
        assert_eq!(error.code, "invalid_argument");
        assert!(sequence().is_empty());
    }

    #[test]
    fn test_submission_stops_when_local_validation_fails_without_calling_the_service() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        SEQUENCE.with(|sequence| sequence.borrow_mut().clear());
        let store =
            CatalogStore::open(&root, Box::new(MockTransport::new(vec![], vec![]))).unwrap();

        let error = store
            .submit(
                "https://github.com/o/lzpmarket-demo",
                local_read_fixture_mismatch,
            )
            .unwrap_err();
        assert_eq!(error.code, "parse_error");
        // Only the local read ran; nothing was sent to the service.
        assert_eq!(sequence(), vec!["local".to_owned()]);
    }

    #[test]
    fn test_first_list_fetches_the_market_when_no_cache_exists() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let mock = Arc::new(MockTransport::new(
            vec![Ok(static_catalog_json(
                1,
                json!([row("https://github.com/o/lzpmarket-a", 1, "published")]),
            ))],
            vec![],
        ));
        let store = CatalogStore::open(&root, Box::new(Arc::clone(&mock))).unwrap();

        // No cache yet: the read reaches the service once and serves the rows.
        let listed = store.list(0, 20).unwrap();
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["repositories"].as_array().unwrap().len(), 1);
        assert!(listed["refreshError"].is_null());
        // The second read is within the TTL and does not fetch again.
        let second = store.list(0, 20).unwrap();
        assert_eq!(second["total"], 1);
        assert!(second["refreshError"].is_null());
        assert_eq!(mock.seen_get_calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn test_a_catalog_without_repositories_is_rejected_and_keeps_the_old_cache() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        // First read is complete; the second document is truncated and has no
        // `repositories` array, so it must not replace the good snapshot.
        let complete = static_catalog_json(
            1,
            json!([row("https://github.com/o/lzpmarket-a", 1, "published")]),
        );
        let truncated =
            br#"{"schema":1,"version":2,"generatedAt":"2026-10-25T15:58:22Z"}"#.to_vec();
        let mock = Arc::new(MockTransport::new(
            vec![Ok(complete), Ok(truncated)],
            vec![],
        ));
        let store = CatalogStore::open(&root, Box::new(Arc::clone(&mock))).unwrap();

        assert_eq!(store.update(true).unwrap()["total"], 1);
        let error = store.update(true).unwrap_err();
        assert_eq!(error.code, "parse_error");
        // The complete cache is untouched and still served.
        let listed = store.list(0, 20).unwrap();
        assert_eq!(listed["total"], 1);
        assert_eq!(
            store.list(0, 20).unwrap()["repositories"][0]["githubUrl"],
            "https://github.com/o/lzpmarket-a"
        );
        assert_eq!(mock.seen_get_calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn test_settings_default_to_automatic_and_persist() {
        let directory = temporary_root();
        let root = directory.path().to_string_lossy().into_owned();
        let store =
            CatalogStore::open(&root, Box::new(MockTransport::new(vec![], vec![]))).unwrap();
        assert_eq!(store.settings(None).unwrap()["automaticUpdates"], true);
        assert_eq!(
            store.settings(Some(false)).unwrap()["automaticUpdates"],
            false
        );
        assert_eq!(store.settings(None).unwrap()["automaticUpdates"], false);
    }

    /// The injected local read: mirrors `crate::lzpmarket::execute(Read)` well
    /// enough to record the call and hand back one validated metadata block.
    fn local_read_fixture(action: crate::lzpmarket::LzpMarketAction) -> CoreResult<Value> {
        let crate::lzpmarket::LzpMarketAction::Read { url, force, .. } = action else {
            panic!("submission must issue a Read");
        };
        assert!(force, "submission must force a real read");
        record("local");
        let name = url.rsplit('/').next().unwrap_or_default().to_owned();
        Ok(json!({ "githubUrl": url, "metadata": { "name": name } }))
    }

    /// A local read whose metadata name disagrees with the repository name.
    fn local_read_fixture_mismatch(action: crate::lzpmarket::LzpMarketAction) -> CoreResult<Value> {
        let crate::lzpmarket::LzpMarketAction::Read { url, .. } = action else {
            panic!("submission must issue a Read");
        };
        record("local");
        Ok(json!({ "githubUrl": url, "metadata": { "name": "other-name" } }))
    }
}
