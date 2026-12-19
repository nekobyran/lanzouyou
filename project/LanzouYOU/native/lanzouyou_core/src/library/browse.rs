use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use once_cell::sync::Lazy;
use reqwest::Url;

use crate::{
    error::{CoreError, CoreResult},
    operation::OperationHandle,
};

use super::{
    api::{self, ItemContext, PageState},
    html::{self, ParsedPage},
    model::{
        LibraryCollectResult, LibraryFolder, LibraryItem, LibraryProbeResult, LibrarySource,
        LibrarySourceKind, PublicLibrarySource,
    },
    network_profile::{self, NetworkScope, UserAgentProfile},
    rate_limit::RateLimiter,
    security::sanitize_access_code_error,
    session::{wait_cooperatively, LibraryTransport},
    url::{
        join_page_url, normalize_public_share_url, origin, parse_folder_target, safe_asset_url,
        same_origin_endpoint, validate_page_url, FolderTarget, SecurityPolicy,
    },
};

const PAGE_SIZE: usize = 50;
const MAX_LIBRARY_SOURCES: usize = 4_096;
const MAX_COLLECT_ROOTS: usize = 1_000;
const MAX_COLLECT_FILES: usize = 50_000;
const UNKNOWN_INITIAL_INTERVAL_MS: u64 = 640;
const UNKNOWN_NEXT_INTERVAL_MS: u64 = 420;
const MAX_PAGE_INTERVAL_MS: u64 = 4_200;
const MAX_SOURCE_PROFILES: usize = 512;

/// Progress tracker for directory pagination without a fixed total page cap.
///
/// Mirrors the golden Lanzou index walk: a page counts as progress when it is
/// non-empty and its fingerprint (`size`, first url, last url) has not been seen
/// before. A repeated fingerprint means the mirror replayed a page while still
/// advertising `hasMore` leaves traversal incomplete; callers report a retryable
/// pagination error rather than publishing completion or looping forever.
#[derive(Default)]
pub(crate) struct PageProgress {
    fingerprints: HashSet<String>,
}

impl PageProgress {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn fingerprint(page_keys: &[String]) -> Option<String> {
        let first = page_keys.first()?;
        let last = page_keys.last()?;
        Some(format!("{}\n{first}\n{last}", page_keys.len()))
    }

    /// Record one page and return `true` when it made observable progress.
    pub(crate) fn observe(&mut self, page_keys: &[String]) -> bool {
        match Self::fingerprint(page_keys) {
            Some(fingerprint) => self.fingerprints.insert(fingerprint),
            None => false,
        }
    }
}

/// Golden 1.8 incomplete-pagination message shared by every directory walk.
///
/// A listing that still advertises `hasMore` after an empty page or a repeated
/// page fingerprint is a transient stall, not a normal end of the folder.
pub(crate) const INCOMPLETE_PAGINATION_MESSAGE: &str = "目录分页停滞：未取得新进展，未完整展开";

/// Retryable error for a directory walk that could not be completed.
pub(crate) fn incomplete_pagination_error() -> CoreError {
    CoreError::remote(INCOMPLETE_PAGINATION_MESSAGE, true)
}

/// Golden 1.8 directory-walk stop decision.
///
/// `has_more` is the server's promise that another page exists. An empty page,
/// or a repeated page fingerprint after the first page, contradicts that
/// promise: the walk is incomplete rather than cleanly finished. An explicit
/// caller `maxPages` bound is enforced by the caller's own loop range and is
/// deliberately not part of this decision.
pub(crate) fn directory_page_stalled(
    has_more: bool,
    empty_page: bool,
    page: u32,
    progressed: bool,
) -> bool {
    has_more && (empty_page || (page > 1 && !progressed))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectoryAgent {
    Android,
    Desktop,
}

impl DirectoryAgent {
    fn from_profile(profile: UserAgentProfile) -> Self {
        if profile.is_desktop() {
            Self::Desktop
        } else {
            Self::Android
        }
    }

    fn default_profile(self) -> UserAgentProfile {
        match self {
            Self::Android => UserAgentProfile::MobileChrome,
            Self::Desktop => UserAgentProfile::DesktopChrome,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Clone, Debug)]
struct SourceProfile {
    android_template: html::PageTemplate,
    desktop_template: html::PageTemplate,
    android_initial_ms: u64,
    android_next_ms: u64,
    desktop_initial_ms: u64,
    desktop_next_ms: u64,
}

impl Default for SourceProfile {
    fn default() -> Self {
        Self {
            android_template: html::PageTemplate::Unknown,
            desktop_template: html::PageTemplate::Unknown,
            android_initial_ms: UNKNOWN_INITIAL_INTERVAL_MS,
            android_next_ms: UNKNOWN_NEXT_INTERVAL_MS,
            desktop_initial_ms: UNKNOWN_INITIAL_INTERVAL_MS,
            desktop_next_ms: UNKNOWN_NEXT_INTERVAL_MS,
        }
    }
}

impl SourceProfile {
    fn observe_template(&mut self, agent: DirectoryAgent, template: html::PageTemplate) {
        if template == html::PageTemplate::Unknown {
            return;
        }
        let target = match agent {
            DirectoryAgent::Android => &mut self.android_template,
            DirectoryAgent::Desktop => &mut self.desktop_template,
        };
        if *target == template {
            return;
        }
        *target = template;
        self.refresh_intervals();
    }

    fn refresh_intervals(&mut self) {
        self.android_initial_ms = template_initial_ms(
            DirectoryAgent::Android,
            self.android_template,
            self.desktop_template,
        );
        self.android_next_ms = template_next_ms(
            DirectoryAgent::Android,
            self.android_template,
            self.desktop_template,
        );
        self.desktop_initial_ms = template_initial_ms(
            DirectoryAgent::Desktop,
            self.desktop_template,
            self.android_template,
        );
        self.desktop_next_ms = template_next_ms(
            DirectoryAgent::Desktop,
            self.desktop_template,
            self.android_template,
        );
    }

    fn interval_ms(&self, agent: DirectoryAgent, page: u32) -> u64 {
        match (agent, page <= 1) {
            (DirectoryAgent::Android, true) => self.android_initial_ms,
            (DirectoryAgent::Android, false) => self.android_next_ms,
            (DirectoryAgent::Desktop, true) => self.desktop_initial_ms,
            (DirectoryAgent::Desktop, false) => self.desktop_next_ms,
        }
    }

    fn backoff_ms(&mut self, agent: DirectoryAgent, page: u32) -> u64 {
        let current = self.interval_ms(agent, page);
        let next = current
            .saturating_mul(2)
            .max(current.saturating_add(300))
            .min(MAX_PAGE_INTERVAL_MS);
        match (agent, page <= 1) {
            (DirectoryAgent::Android, true) => self.android_initial_ms = next,
            (DirectoryAgent::Android, false) => self.android_next_ms = next,
            (DirectoryAgent::Desktop, true) => self.desktop_initial_ms = next,
            (DirectoryAgent::Desktop, false) => self.desktop_next_ms = next,
        }
        next
    }
}

fn template_initial_ms(
    agent: DirectoryAgent,
    template: html::PageTemplate,
    peer_template: html::PageTemplate,
) -> u64 {
    match (agent, template) {
        (DirectoryAgent::Desktop, html::PageTemplate::Minimal) => 560,
        (DirectoryAgent::Android, html::PageTemplate::Minimal)
            if peer_template == html::PageTemplate::Minimal =>
        {
            520
        }
        (DirectoryAgent::Android, html::PageTemplate::Minimal) => 560,
        (_, html::PageTemplate::Classic) => 520,
        (_, html::PageTemplate::Unknown) => UNKNOWN_INITIAL_INTERVAL_MS,
    }
}

fn template_next_ms(
    agent: DirectoryAgent,
    template: html::PageTemplate,
    peer_template: html::PageTemplate,
) -> u64 {
    match (agent, template) {
        (DirectoryAgent::Desktop, html::PageTemplate::Minimal) => 360,
        (DirectoryAgent::Android, html::PageTemplate::Minimal)
            if peer_template == html::PageTemplate::Minimal =>
        {
            320
        }
        (DirectoryAgent::Android, html::PageTemplate::Minimal) => 360,
        (_, html::PageTemplate::Classic) => 320,
        (_, html::PageTemplate::Unknown) => UNKNOWN_NEXT_INTERVAL_MS,
    }
}

#[derive(Default)]
struct SourceProfileStore {
    profiles: HashMap<String, SourceProfile>,
    recency: VecDeque<String>,
}

impl SourceProfileStore {
    fn with_profile<R>(&mut self, key: &str, operation: impl FnOnce(&mut SourceProfile) -> R) -> R {
        if self.profiles.contains_key(key) {
            self.touch(key);
        } else {
            while self.profiles.len() >= MAX_SOURCE_PROFILES {
                let candidate = self.recency.pop_front().or_else(|| {
                    self.profiles
                        .keys()
                        .filter(|candidate| candidate.as_str() != key)
                        .min()
                        .cloned()
                });
                let Some(candidate) = candidate else {
                    break;
                };
                if candidate != key && self.profiles.remove(&candidate).is_some() {
                    break;
                }
            }
            self.profiles
                .insert(key.to_owned(), SourceProfile::default());
            self.recency.push_back(key.to_owned());
        }
        operation(
            self.profiles
                .get_mut(key)
                .expect("current source profile must exist"),
        )
    }

    fn touch(&mut self, key: &str) {
        if let Some(index) = self.recency.iter().position(|candidate| candidate == key) {
            self.recency.remove(index);
        }
        self.recency.push_back(key.to_owned());
    }
}

static SOURCE_PROFILES: Lazy<Mutex<SourceProfileStore>> =
    Lazy::new(|| Mutex::new(SourceProfileStore::default()));

fn normalize_source_for_policy(
    mut source: LibrarySource,
    policy: &SecurityPolicy,
) -> CoreResult<LibrarySource> {
    if matches!(policy, SecurityPolicy::Production) {
        source.share_url = normalize_public_share_url(&source.share_url, policy)?;
    }
    Ok(source)
}

fn source_profile_key(value: &str) -> String {
    let root = parse_folder_target(value).root_url;
    let Ok(mut parsed) = Url::parse(root.trim()) else {
        return root.trim().to_owned();
    };
    parsed.set_fragment(None);
    parsed.to_string()
}

fn with_source_profile<R>(key: &str, operation: impl FnOnce(&mut SourceProfile) -> R) -> R {
    SOURCE_PROFILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .with_profile(key, operation)
}

fn observe_source_template(key: &str, agent: DirectoryAgent, template: html::PageTemplate) {
    with_source_profile(key, |profile| profile.observe_template(agent, template));
}

fn source_interval(key: &str, agent: DirectoryAgent, page: u32) -> Duration {
    let base = with_source_profile(key, |profile| profile.interval_ms(agent, page));
    // Deterministic per-request jitter keeps independent sources from hitting the
    // shared egress IP on the same phase, without changing the learned interval
    // itself or the RateLimiter contract.
    Duration::from_millis(base.saturating_add(stable_jitter_ms(key, agent, page)))
}

fn stable_jitter_ms(key: &str, agent: DirectoryAgent, page: u32) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key
        .as_bytes()
        .iter()
        .chain(b"|".iter())
        .chain(agent.key().as_bytes())
        .chain(b"|".iter())
        .chain(page.to_le_bytes().iter())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash % 161
}

fn source_backoff(key: &str, agent: DirectoryAgent, page: u32) -> Duration {
    Duration::from_millis(with_source_profile(key, |profile| {
        profile.backoff_ms(agent, page)
    }))
}

fn share_cancelled_error() -> CoreError {
    CoreError::new("share_cancelled", "分享已取消", false)
}

fn password_required_error() -> CoreError {
    CoreError::new("password_required", "分享需要正确的访问码", false)
}

fn is_share_cancelled_error(error: &CoreError) -> bool {
    error.code == "share_cancelled"
}

fn is_terminal_source_error(error: &CoreError) -> bool {
    // A single Lanzou base origin or UA can return a synthetic "分享已取消" shell
    // for a still-valid /s, /u or b* share. Keep password/cancel terminal, but
    // let share_cancelled participate in the normal route/UA fallback and only
    // surface it when every candidate agrees.
    matches!(error.code, "password_required" | "cancelled")
}

fn is_password_required_page(html: &str) -> bool {
    if html.contains("filemoreajax.php") {
        return false;
    }
    let normalized = html.to_lowercase();
    let has_password_control = [
        "pwdload",
        "passwddiv",
        "type=\"password\"",
        "type='password'",
        "name=\"pwd\"",
        "name='pwd'",
    ]
    .into_iter()
    .any(|marker| normalized.contains(marker));
    let asks_for_code = [
        "请输入访问密码",
        "请输入密码",
        "请输入访问码",
        "请输入提取码",
        "password required",
        "enter password",
    ]
    .into_iter()
    .any(|marker| normalized.contains(marker));
    has_password_control && asks_for_code
}

fn sanitize_source_error(error: CoreError, has_access_code: bool) -> CoreError {
    if is_share_cancelled_error(&error) {
        error
    } else {
        sanitize_access_code_error(error, has_access_code)
    }
}

fn load_directory_page(
    source: &LibrarySource,
    target: &FolderTarget,
    transport: &LibraryTransport,
    profile_key: &str,
    agent: DirectoryAgent,
) -> CoreResult<LoadedDirectoryPage> {
    load_directory_page_with_constraints(
        source,
        target,
        transport,
        profile_key,
        agent,
        agent.default_profile(),
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn load_directory_page_with_constraints(
    source: &LibrarySource,
    target: &FolderTarget,
    transport: &LibraryTransport,
    profile_key: &str,
    agent: DirectoryAgent,
    user_agent: UserAgentProfile,
    operation: Option<&OperationHandle>,
    deadline: Option<Instant>,
) -> CoreResult<LoadedDirectoryPage> {
    let response = transport.get_guarded_with_agent_constrained(
        &target.root_url,
        "",
        user_agent.user_agent(),
        operation,
        deadline,
    )?;
    if html::is_verification_challenge(&response.html) {
        // Defensive: a challenge shell must never fall through to "no directory
        // endpoint" and trigger another route swap.
        network_profile::mark_challenged(&response.url);
        return Err(html::verification_required_error(&response.url));
    }
    let base_url = Url::parse(&response.url).map_err(|_| CoreError::parse("分享页面 URL 无效"))?;
    let mut parsed = html::parse_page(&response.html, &base_url);
    if parsed.cancelled {
        return Err(share_cancelled_error());
    }
    observe_source_template(profile_key, agent, parsed.template);
    if parsed.listing_endpoint.is_empty() {
        if let Some(single) = html::parse_single_file_page(&response.html, &base_url) {
            let item = single_file_item(source, &response.url, single)?;
            parsed.title.clone_from(&item.title);
            parsed.description.clone_from(&item.description);
            return Ok(LoadedDirectoryPage {
                page_url: response.url,
                page: parsed,
                listing_endpoint: String::new(),
                folder_endpoint: String::new(),
                search_endpoint: String::new(),
                single_item: Some(item),
            });
        }
        if is_password_required_page(&response.html) {
            return Err(password_required_error());
        }
        return Err(CoreError::parse("未找到蓝奏目录或单文件接口"));
    }
    let listing_endpoint = same_origin_endpoint(
        &response.url,
        &parsed.listing_endpoint,
        "/filemoreajax.php",
        &transport.policy,
    )?
    .to_string();
    let folder_endpoint = if parsed.folder_endpoint.is_empty() {
        String::new()
    } else {
        same_origin_endpoint(
            &response.url,
            &parsed.folder_endpoint,
            "/foldermoreajax.php",
            &transport.policy,
        )?
        .to_string()
    };
    let search_endpoint = if parsed.search_endpoint.is_empty() {
        String::new()
    } else {
        same_origin_endpoint(
            &response.url,
            &parsed.search_endpoint,
            "/search/s.php",
            &transport.policy,
        )?
        .to_string()
    };
    if !target.title.is_empty() {
        parsed.title.clone_from(&target.title);
    }
    if !target.description.is_empty() {
        parsed.description.clone_from(&target.description);
    }
    if parsed.title.is_empty() {
        parsed.title = if source.title.is_empty() {
            source.share_url.clone()
        } else {
            source.title.clone()
        };
    }
    Ok(LoadedDirectoryPage {
        page_url: response.url,
        page: parsed,
        listing_endpoint,
        folder_endpoint,
        search_endpoint,
        single_item: None,
    })
}

fn single_file_item(
    source: &LibrarySource,
    page_url: &str,
    single: html::ParsedSingleFile,
) -> CoreResult<LibraryItem> {
    if single.title.chars().count() > 512
        || single.size.chars().count() > 128
        || single.time.chars().count() > 64
        || single.description.chars().count() > 4_096
        || single.description.contains('\0')
    {
        return Err(CoreError::remote("单文件分享信息过大或格式无效", false));
    }
    let icon_url = if single.icon_url.is_empty() {
        String::new()
    } else {
        Url::parse(page_url)
            .ok()
            .and_then(|base| base.join(&single.icon_url).ok())
            .and_then(|url| safe_asset_url(url.as_str()))
            .unwrap_or_default()
    };
    Ok(LibraryItem {
        source_id: source.source_id.clone(),
        title: single.title,
        url: page_url.to_owned(),
        share_url: page_url.to_owned(),
        size: single.size,
        time: single.time,
        icon_url,
        source: source.title.clone(),
        description: single.description,
        is_folder: false,
        ..LibraryItem::default()
    })
}

struct LoadedDirectoryPage {
    page_url: String,
    page: ParsedPage,
    listing_endpoint: String,
    folder_endpoint: String,
    search_endpoint: String,
    single_item: Option<LibraryItem>,
}

pub(crate) struct Browser {
    premium: Option<super::premium_share::PremiumBrowser>,
    source: LibrarySource,
    target: FolderTarget,
    profile_key: String,
    agent: DirectoryAgent,
    user_agent: UserAgentProfile,
    transport: LibraryTransport,
    limiter: Arc<RateLimiter>,
    page_url: String,
    page: ParsedPage,
    listing_endpoint: String,
    folder_endpoint: String,
    search_endpoint: String,
    single_item: Option<LibraryItem>,
}

impl Browser {
    pub(crate) fn open(
        source: LibrarySource,
        transport: LibraryTransport,
        limiter: Arc<RateLimiter>,
    ) -> CoreResult<Self> {
        Self::open_with_constraints(source, transport, limiter, None, None)
    }

    pub(crate) fn open_with_constraints(
        source: LibrarySource,
        transport: LibraryTransport,
        limiter: Arc<RateLimiter>,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<Self> {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let source = normalize_source_for_policy(source, &transport.policy)?;
        validate_source(&source)?;
        if super::premium_share::is_premium_share(&source.share_url) {
            return Self::open_premium(source, transport, limiter, operation, deadline);
        }
        let profile_key = source_profile_key(&source.share_url);
        let routes = network_profile::candidates(&source.share_url, NetworkScope::FileList)?;
        let enforce_cooldown = matches!(&transport.policy, SecurityPolicy::Production);
        let attempt_source = source.clone();
        let attempt_profile_key = profile_key.clone();
        let attempt_transport = transport.clone();
        let attempt_operation = operation.cloned();
        let (route, (target, agent, winning_transport, loaded)) =
            network_profile::race_candidates(routes, enforce_cooldown, move |route| {
                if let Some(operation) = attempt_operation.as_ref() {
                    operation.check_cancelled()?;
                }
                let target = parse_folder_target(&route.url);
                let agent = DirectoryAgent::from_profile(route.agent);
                let route_transport = attempt_transport.clone();
                let loaded = load_directory_page_with_constraints(
                    &attempt_source,
                    &target,
                    &route_transport,
                    &attempt_profile_key,
                    agent,
                    route.agent,
                    attempt_operation.as_ref(),
                    deadline,
                )?;
                Ok((target, agent, route_transport, loaded))
            })?;
        network_profile::observe_success(&source.share_url, NetworkScope::FileList, &route);
        Ok(Self::from_loaded(
            source,
            target,
            profile_key,
            agent,
            route.agent,
            winning_transport,
            limiter,
            loaded,
        ))
    }

    fn open_for_agent(
        source: LibrarySource,
        transport: LibraryTransport,
        limiter: Arc<RateLimiter>,
        agent: DirectoryAgent,
    ) -> CoreResult<Self> {
        let source = normalize_source_for_policy(source, &transport.policy)?;
        validate_source(&source)?;
        if super::premium_share::is_premium_share(&source.share_url) {
            return Self::open_premium(source, transport, limiter, None, None);
        }
        let target = parse_folder_target(&source.share_url);
        let profile_key = source_profile_key(&target.root_url);
        let loaded = load_directory_page(&source, &target, &transport, &profile_key, agent)?;
        Ok(Self::from_loaded(
            source,
            target,
            profile_key,
            agent,
            agent.default_profile(),
            transport,
            limiter,
            loaded,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_loaded(
        source: LibrarySource,
        target: FolderTarget,
        profile_key: String,
        agent: DirectoryAgent,
        user_agent: UserAgentProfile,
        transport: LibraryTransport,
        limiter: Arc<RateLimiter>,
        loaded: LoadedDirectoryPage,
    ) -> Self {
        Self {
            premium: None,
            source,
            target,
            profile_key,
            agent,
            user_agent,
            transport,
            limiter,
            page_url: loaded.page_url,
            page: loaded.page,
            listing_endpoint: loaded.listing_endpoint,
            folder_endpoint: loaded.folder_endpoint,
            search_endpoint: loaded.search_endpoint,
            single_item: loaded.single_item,
        }
    }

    fn open_premium(
        source: LibrarySource,
        transport: LibraryTransport,
        limiter: Arc<RateLimiter>,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<Self> {
        let premium = super::premium_share::PremiumBrowser::open(
            source.clone(),
            transport.clone(),
            operation,
            deadline,
        )?;
        let metadata = premium.metadata();
        Ok(Self {
            premium: Some(premium),
            target: parse_folder_target(&source.share_url),
            profile_key: source.share_url.clone(),
            page_url: source.share_url.clone(),
            source,
            agent: DirectoryAgent::Desktop,
            user_agent: UserAgentProfile::DesktopChrome,
            transport,
            limiter,
            page: ParsedPage {
                title: metadata.title,
                publisher: metadata.publisher,
                avatar_url: metadata.avatar_url,
                description: metadata.description,
                save_url: metadata.save_url,
                ..ParsedPage::default()
            },
            listing_endpoint: String::new(),
            folder_endpoint: String::new(),
            search_endpoint: String::new(),
            single_item: None,
        })
    }

    fn reload_from_route_candidates(
        &mut self,
        scope: NetworkScope,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<()> {
        let current_origin = origin(&self.page_url, &self.transport.policy).unwrap_or_default();
        let mut routes = network_profile::candidates(&self.source.share_url, scope)?;
        routes.retain(|route| route.origin != current_origin || route.agent != self.user_agent);
        // Retry the same site with another UA before hopping mirrors: a reload is
        // usually a page-shape issue, and switching sites re-arms the WAF.
        routes.sort_by_key(|route| route.origin != current_origin);
        if routes.is_empty() {
            return Err(CoreError::remote("没有其他可用的蓝奏线路", true));
        }

        let attempt_source = self.source.clone();
        let attempt_profile_key = self.profile_key.clone();
        let attempt_transport = self.transport.clone();
        let attempt_operation = operation.cloned();
        let enforce_cooldown = matches!(&self.transport.policy, SecurityPolicy::Production);
        let (route, (target, agent, winning_transport, loaded)) =
            network_profile::race_candidates(routes, enforce_cooldown, move |route| {
                if let Some(operation) = attempt_operation.as_ref() {
                    operation.check_cancelled()?;
                }
                let target = parse_folder_target(&route.url);
                let agent = DirectoryAgent::from_profile(route.agent);
                let route_transport = attempt_transport.clone();
                let loaded = load_directory_page_with_constraints(
                    &attempt_source,
                    &target,
                    &route_transport,
                    &attempt_profile_key,
                    agent,
                    route.agent,
                    attempt_operation.as_ref(),
                    deadline,
                )?;
                Ok((target, agent, route_transport, loaded))
            })?;
        network_profile::observe_success(&self.source.share_url, scope, &route);
        self.target = target;
        self.transport = winning_transport;
        self.apply_loaded_page(agent, route.agent, loaded);
        Ok(())
    }
    pub(crate) fn browse_page(&mut self, requested_page: u32) -> CoreResult<LibraryFolder> {
        self.browse_page_with_constraints(requested_page, None, None)
    }

    pub(crate) fn browse_page_with_constraints(
        &mut self,
        requested_page: u32,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<LibraryFolder> {
        if let Some(premium) = &self.premium {
            return premium.browse(requested_page, operation, deadline);
        }
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        let page_number = requested_page.max(1);
        // Golden Lanzou parity: the directory listing walk has no fixed page
        // ceiling. Callers terminate through hasMore and the page-progress
        // fingerprint instead of an arbitrary "page <= 100" guard.
        if self.single_item.is_some() {
            return self.browse_page_once_with_constraints(page_number, operation, deadline);
        }
        if page_number == 1
            && self.page.empty_hint
            && self.page.static_folders.is_empty()
            && self.folder_endpoint.is_empty()
        {
            return Ok(self.metadata_folder());
        }
        let mut empty = None;
        match self.browse_page_once_with_constraints(page_number, operation, deadline) {
            Ok(folder) if !folder.items.is_empty() => {
                return Ok(folder);
            }
            Ok(folder) => empty = Some(folder),
            Err(error) if is_terminal_source_error(&error) => return Err(error),
            Err(_) => {}
        }

        if let Err(error) =
            self.reload_from_route_candidates(NetworkScope::FileList, operation, deadline)
        {
            return empty.ok_or(error);
        }
        match self.browse_page_once_with_constraints(page_number, operation, deadline) {
            Ok(folder) if !folder.items.is_empty() => Ok(folder),
            Ok(folder) => Ok(empty.unwrap_or(folder)),
            Err(error) if is_terminal_source_error(&error) => Err(error),
            Err(error) => empty.ok_or(error),
        }
    }

    fn browse_page_once(&self, page_number: u32) -> CoreResult<LibraryFolder> {
        self.browse_page_once_with_constraints(page_number, None, None)
    }

    fn browse_page_once_with_constraints(
        &self,
        page_number: u32,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<LibraryFolder> {
        if let Some(premium) = &self.premium {
            return premium.browse(page_number, operation, deadline);
        }
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        if let Some(item) = &self.single_item {
            return Ok(LibraryFolder {
                source_id: self.source.source_id.clone(),
                kind: LibrarySourceKind::SingleSoftware,
                title: self.page.title.clone(),
                publisher: self.page.publisher.clone(),
                avatar_url: self.page.avatar_url.clone(),
                description: self.page.description.clone(),
                save_url: String::new(),
                url: self.source.share_url.clone(),
                folder_id: String::new(),
                page: page_number,
                has_more: false,
                next_page_ready_at_ms: 0,
                remote_search: false,
                items: if page_number == 1 {
                    vec![item.clone()]
                } else {
                    Vec::new()
                },
                api_folder_count: 0,
            });
        }
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let mut api_folder_count = 0;
        if page_number == 1 {
            if self.target.folder_id.is_empty() {
                for item in self.static_folders()? {
                    if seen.insert(item.url.clone()) {
                        items.push(item);
                    }
                }
            }
            let (folders, raw_count) = self.folder_page_with_constraints(1, operation, deadline)?;
            api_folder_count = raw_count;
            for item in folders {
                if seen.insert(item.url.clone()) {
                    items.push(item);
                }
            }
        }
        let (files, raw_count) =
            self.file_page_with_constraints(page_number, operation, deadline)?;
        let valid_files = files.len();
        for item in files {
            if seen.insert(item.url.clone()) {
                items.push(item);
            }
        }
        let has_more = raw_count >= PAGE_SIZE && valid_files > 0;
        let kind = if page_number == 1
            && !has_more
            && items.len() == 1
            && !items[0].is_folder
            && api_folder_count == 0
        {
            LibrarySourceKind::SingleSoftware
        } else {
            LibrarySourceKind::Directory
        };
        let key = self.directory_rate_key();
        Ok(LibraryFolder {
            source_id: self.source.source_id.clone(),
            kind,
            title: self.page.title.clone(),
            publisher: self.page.publisher.clone(),
            avatar_url: self.page.avatar_url.clone(),
            description: self.page.description.clone(),
            save_url: self.page.save_url.clone(),
            url: self.source.share_url.clone(),
            folder_id: self.target.folder_id.clone(),
            page: page_number,
            has_more,
            next_page_ready_at_ms: if has_more {
                self.limiter.ready_at_ms(&key)
            } else {
                0
            },
            remote_search: self.searchable(),
            items,
            api_folder_count,
        })
    }

    fn apply_loaded_page(
        &mut self,
        agent: DirectoryAgent,
        user_agent: UserAgentProfile,
        loaded: LoadedDirectoryPage,
    ) {
        self.agent = agent;
        self.user_agent = user_agent;
        self.page_url = loaded.page_url;
        self.page = loaded.page;
        self.listing_endpoint = loaded.listing_endpoint;
        self.folder_endpoint = loaded.folder_endpoint;
        self.search_endpoint = loaded.search_endpoint;
        self.single_item = loaded.single_item;
    }

    pub(crate) fn metadata_folder(&self) -> LibraryFolder {
        if let Some(premium) = &self.premium {
            return premium.metadata();
        }
        LibraryFolder {
            source_id: self.source.source_id.clone(),
            kind: if self.single_item.is_some() {
                LibrarySourceKind::SingleSoftware
            } else {
                LibrarySourceKind::Directory
            },
            title: if self.page.title.is_empty() {
                self.source.title.clone()
            } else {
                self.page.title.clone()
            },
            publisher: self.page.publisher.clone(),
            avatar_url: self.page.avatar_url.clone(),
            description: self.page.description.clone(),
            save_url: self.page.save_url.clone(),
            url: self.source.share_url.clone(),
            folder_id: self.target.folder_id.clone(),
            page: 1,
            has_more: false,
            next_page_ready_at_ms: 0,
            remote_search: self.searchable(),
            items: Vec::new(),
            api_folder_count: 0,
        }
    }

    pub(crate) fn searchable(&self) -> bool {
        !self.search_endpoint.is_empty() && !self.page.search_sign.is_empty()
    }

    pub(crate) fn ensure_search_capability_with_constraints(
        &mut self,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<bool> {
        if self.premium.is_some() {
            return Ok(false);
        }
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        if self.single_item.is_some() {
            return Ok(false);
        }
        if self.searchable() {
            return Ok(true);
        }

        let routes =
            network_profile::candidates(&self.source.share_url, NetworkScope::DirectorySearch)?;
        let attempt_source = self.source.clone();
        let attempt_profile_key = self.profile_key.clone();
        let attempt_transport = self.transport.clone();
        let attempt_operation = operation.cloned();
        let enforce_cooldown = matches!(&self.transport.policy, SecurityPolicy::Production);
        let result = network_profile::race_candidates(routes, enforce_cooldown, move |route| {
            if let Some(operation) = attempt_operation.as_ref() {
                operation.check_cancelled()?;
            }
            let target = parse_folder_target(&route.url);
            let agent = DirectoryAgent::from_profile(route.agent);
            let route_transport = attempt_transport.clone();
            let loaded = load_directory_page_with_constraints(
                &attempt_source,
                &target,
                &route_transport,
                &attempt_profile_key,
                agent,
                route.agent,
                attempt_operation.as_ref(),
                deadline,
            )?;
            if loaded.search_endpoint.is_empty() || loaded.page.search_sign.is_empty() {
                return Err(CoreError::parse("当前线路未提供源内搜索能力"));
            }
            Ok((target, agent, route_transport, loaded))
        });
        let Ok((route, (target, agent, winning_transport, loaded))) = result else {
            return Ok(false);
        };
        network_profile::observe_success(
            &self.source.share_url,
            NetworkScope::DirectorySearch,
            &route,
        );
        self.target = target;
        self.transport = winning_transport;
        self.apply_loaded_page(agent, route.agent, loaded);
        Ok(true)
    }

    pub(crate) fn search_page_with_constraints(
        &mut self,
        query: &str,
        page: u32,
        deadline: Option<Instant>,
        operation: Option<&OperationHandle>,
    ) -> CoreResult<PageState> {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        if !self.searchable() {
            return Ok(PageState::End);
        }
        let mut form = BTreeMap::new();
        form.insert("wd".to_owned(), query.to_owned());
        form.insert("sign".to_owned(), self.page.search_sign.clone());
        form.insert("pg".to_owned(), page.to_string());
        if !self.source.password.is_empty() {
            form.insert("pwd".to_owned(), self.source.password.clone());
        }
        let context = self.item_context()?;
        let current_origin = origin(&self.page_url, &self.transport.policy)?;
        let mut profiles = vec![self.user_agent];
        for profile in
            network_profile::preferred_agents(&self.source.share_url, NetworkScope::ApiSearch)
        {
            if !profiles.contains(&profile) {
                profiles.push(profile);
            }
        }

        let mut last_error = None;
        let mut saw_busy = false;
        for profile in profiles {
            if let Some(operation) = operation {
                operation.check_cancelled()?;
            }
            let agent = DirectoryAgent::from_profile(profile);
            let key = self.search_rate_key(profile);
            self.limiter.wait_with_interval_constrained(
                &key,
                deadline,
                source_interval(&self.profile_key, agent, page),
                operation,
            )?;
            let raw = match self.transport.post_form_constrained(
                &self.search_endpoint,
                &form,
                &self.page_url,
                profile.user_agent(),
                operation,
                deadline,
            ) {
                Ok(raw) => raw,
                Err(error) if is_terminal_source_error(&error) => return Err(error),
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            match api::parse_search_page(&raw, &context) {
                Ok(PageState::Busy) => {
                    saw_busy = true;
                    self.limiter
                        .defer(&key, source_backoff(&self.profile_key, agent, page))?;
                }
                Ok(state) => {
                    network_profile::observe_success(
                        &self.source.share_url,
                        NetworkScope::ApiSearch,
                        &network_profile::RouteCandidate {
                            url: self.target.root_url.clone(),
                            origin: current_origin.clone(),
                            agent: profile,
                        },
                    );
                    return Ok(state);
                }
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        if saw_busy {
            Err(CoreError::remote("源内搜索请求过快，请稍后重试", true))
        } else {
            Err(CoreError::remote("源内搜索线路暂不可用", true))
        }
    }

    pub(crate) fn source_title(&self) -> &str {
        &self.page.title
    }

    fn file_page_with_constraints(
        &self,
        page: u32,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<(Vec<LibraryItem>, usize)> {
        let mut form = self.base_form(page);
        if !self.target.folder_id.is_empty() {
            form.insert("folder_id".to_owned(), self.target.folder_id.clone());
            form.insert("ls".to_owned(), "1".to_owned());
        }
        if !self.source.password.is_empty() {
            form.insert("pwd".to_owned(), self.source.password.clone());
            form.insert("ls".to_owned(), "1".to_owned());
        }
        let context = self.item_context()?;
        let key = self.directory_rate_key();
        for _ in 0..3 {
            self.limiter.wait_with_interval_constrained(
                &key,
                deadline,
                source_interval(&self.profile_key, self.agent, page),
                operation,
            )?;
            let raw = self.transport.post_form_constrained(
                &self.listing_endpoint,
                &form,
                &self.page_url,
                self.user_agent.user_agent(),
                operation,
                deadline,
            )?;
            match api::parse_file_page(&raw, &context)? {
                PageState::Items {
                    items, raw_count, ..
                } => return Ok((items, raw_count)),
                PageState::End => return Ok((Vec::new(), 0)),
                PageState::Busy => self
                    .limiter
                    .defer(&key, source_backoff(&self.profile_key, self.agent, page))?,
            }
        }
        Err(CoreError::remote("目录请求过快，请稍后重试", true))
    }

    pub(crate) fn folder_page_with_constraints(
        &self,
        page: u32,
        operation: Option<&OperationHandle>,
        deadline: Option<Instant>,
    ) -> CoreResult<(Vec<LibraryItem>, usize)> {
        if self.folder_endpoint.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let mut form = self.base_form(page);
        if !self.target.folder_id.is_empty() {
            form.insert("folder_id".to_owned(), self.target.folder_id.clone());
            form.insert("ls".to_owned(), "1".to_owned());
        }
        if !self.source.password.is_empty() {
            form.insert("pwd".to_owned(), self.source.password.clone());
            form.insert("ls".to_owned(), "1".to_owned());
        }
        let context = self.item_context()?;
        let key = self.directory_rate_key();
        for _ in 0..3 {
            self.limiter.wait_with_interval_constrained(
                &key,
                deadline,
                source_interval(&self.profile_key, self.agent, page),
                operation,
            )?;
            let raw = self.transport.post_form_constrained(
                &self.folder_endpoint,
                &form,
                &self.page_url,
                self.user_agent.user_agent(),
                operation,
                deadline,
            )?;
            match api::parse_folder_page(&raw, &context, &self.target.root_url)? {
                PageState::Items {
                    items, raw_count, ..
                } => return Ok((items, raw_count)),
                PageState::End => return Ok((Vec::new(), 0)),
                PageState::Busy => self
                    .limiter
                    .defer(&key, source_backoff(&self.profile_key, self.agent, page))?,
            }
        }
        Err(CoreError::remote("目录子文件夹请求过快，请稍后重试", true))
    }

    fn static_folders(&self) -> CoreResult<Vec<LibraryItem>> {
        let mut output = Vec::new();
        for folder in &self.page.static_folders {
            let url = join_page_url(&self.page_url, &folder.href, &self.transport.policy)?;
            output.push(LibraryItem {
                source_id: self.source.source_id.clone(),
                title: folder.title.clone(),
                url: url.to_string(),
                share_url: url.to_string(),
                size: folder.description.clone(),
                icon_url: "https://images.bakstotre.com/assets/images/type/folder.gif".to_owned(),
                source: self.page.title.clone(),
                description: folder.description.clone(),
                is_folder: true,
                ..LibraryItem::default()
            });
        }
        Ok(output)
    }

    fn base_form(&self, page: u32) -> BTreeMap<String, String> {
        let mut form = self.page.form.clone();
        form.insert("pg".to_owned(), page.to_string());
        form
    }

    fn item_context(&self) -> CoreResult<ItemContext> {
        Ok(ItemContext {
            source_id: self.source.source_id.clone(),
            source_title: self.page.title.clone(),
            base_origin: origin(&self.page_url, &self.transport.policy)?,
        })
    }

    fn directory_rate_key(&self) -> String {
        format!(
            "directory|{}|{}|{}|{}",
            self.page_url,
            self.page.fid,
            self.target.folder_id,
            self.agent.key()
        )
    }

    fn search_rate_key(&self, profile: UserAgentProfile) -> String {
        format!(
            "search|{}|{}|{}",
            self.page_url,
            self.page.fid,
            profile.key()
        )
    }
}

pub(crate) fn probe(
    source: LibrarySource,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
) -> CoreResult<LibraryProbeResult> {
    let has_access_code = !source.password.is_empty();
    probe_inner(source, policy, limiter)
        .map_err(|error| sanitize_source_error(error, has_access_code))
}

fn probe_inner(
    source: LibrarySource,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
) -> CoreResult<LibraryProbeResult> {
    let source = normalize_source_for_policy(source, &policy)?;
    if super::premium_share::is_premium_share(&source.share_url) {
        let mut browser = Browser::open(source.clone(), LibraryTransport::build(policy)?, limiter)?;
        let folder = browser.browse_page(1)?;
        return Ok(LibraryProbeResult {
            source: PublicLibrarySource {
                source_id: source.source_id,
                title: folder.title.clone(),
                share_url: source.share_url,
                searchable: false,
                kind: folder.kind,
            },
            folder,
        });
    }
    let mut best: Option<(DirectoryAgent, LibraryFolder, Duration)> = None;
    let mut searchable = false;
    let mut last_error = None;
    let mut first_agent = true;
    for agent in [DirectoryAgent::Android, DirectoryAgent::Desktop] {
        if !first_agent {
            // Back-to-back UA probes from one egress IP are a machine tell.
            wait_cooperatively(Duration::from_millis(180), None, None)?;
        }
        first_agent = false;
        let started = Instant::now();
        let result = (|| {
            let browser = Browser::open_for_agent(
                source.clone(),
                LibraryTransport::build(policy.clone())?,
                limiter.clone(),
                agent,
            )?;
            let supports_search = browser.searchable();
            let folder = browser.browse_page_once(1)?;
            Ok((folder, supports_search))
        })();
        match result {
            Ok((folder, supports_search)) => {
                searchable |= supports_search;
                let elapsed = started.elapsed();
                let replace = best.as_ref().is_none_or(|(_, current, current_elapsed)| {
                    folder.items.len() > current.items.len()
                        || folder.items.len() == current.items.len() && elapsed < *current_elapsed
                });
                if replace {
                    best = Some((agent, folder, elapsed));
                }
            }
            Err(error) if is_terminal_source_error(&error) => return Err(error),
            Err(error) => last_error = Some(error),
        }
    }
    let (agent, mut folder, _) = best
        .ok_or_else(|| last_error.unwrap_or_else(|| CoreError::remote("蓝奏目录暂不可用", true)))?;

    if let Ok(route_origin) = origin(&source.share_url, &policy) {
        network_profile::observe_success(
            &source.share_url,
            NetworkScope::FileList,
            &network_profile::RouteCandidate {
                url: source.share_url.clone(),
                origin: route_origin,
                agent: agent.default_profile(),
            },
        );
    }
    folder.remote_search = searchable;
    Ok(LibraryProbeResult {
        source: PublicLibrarySource {
            source_id: source.source_id,
            title: folder.title.clone(),
            share_url: source.share_url,
            searchable,
            kind: folder.kind,
        },
        folder,
    })
}

pub(crate) fn metadata(
    source: LibrarySource,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
) -> CoreResult<LibraryFolder> {
    let has_access_code = !source.password.is_empty();
    let result = (|| {
        let browser = Browser::open(source, LibraryTransport::build(policy)?, limiter)?;
        Ok(browser.metadata_folder())
    })();
    result.map_err(|error| sanitize_source_error(error, has_access_code))
}

pub(crate) fn browse(
    source: LibrarySource,
    page: u32,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
) -> CoreResult<LibraryFolder> {
    let has_access_code = !source.password.is_empty();
    let result =
        (|| Browser::open(source, LibraryTransport::build(policy)?, limiter)?.browse_page(page))();
    result.map_err(|error| sanitize_source_error(error, has_access_code))
}

pub(crate) fn collect(
    roots: Vec<LibraryItem>,
    sources: Vec<LibrarySource>,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
) -> CoreResult<LibraryCollectResult> {
    collect_controlled(roots, sources, policy, limiter, true, None)
}

pub(crate) fn collect_controlled(
    roots: Vec<LibraryItem>,
    sources: Vec<LibrarySource>,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    recursive: bool,
    operation: Option<&OperationHandle>,
) -> CoreResult<LibraryCollectResult> {
    let has_access_code = sources.iter().any(|source| !source.password.is_empty());
    collect_inner(roots, sources, policy, limiter, recursive, operation)
        .map_err(|error| sanitize_source_error(error, has_access_code))
}

fn collect_inner(
    roots: Vec<LibraryItem>,
    sources: Vec<LibrarySource>,
    policy: SecurityPolicy,
    limiter: Arc<RateLimiter>,
    recursive: bool,
    operation: Option<&OperationHandle>,
) -> CoreResult<LibraryCollectResult> {
    if roots.len() > MAX_COLLECT_ROOTS {
        return Err(CoreError::invalid("一次最多选择 1000 个项目"));
    }
    if sources.len() > MAX_LIBRARY_SOURCES {
        return Err(CoreError::invalid("软件源数量不能超过 4096 个"));
    }
    let mut source_map = HashMap::with_capacity(sources.len());
    for source in sources {
        validate_source(&source)?;
        if source_map
            .insert(source.source_id.clone(), source)
            .is_some()
        {
            return Err(CoreError::invalid("软件源 sourceId 重复"));
        }
    }
    let mut files = Vec::new();
    let mut file_keys = HashSet::new();
    let mut folders = VecDeque::new();
    let mut folder_keys = HashSet::new();
    for item in roots {
        validate_collect_item(&item, &policy)?;
        if item.is_folder {
            enqueue_folder(&mut folders, &mut folder_keys, item);
        } else {
            add_file(&mut files, &mut file_keys, item);
            if files.len() > MAX_COLLECT_FILES {
                return Err(CoreError::invalid("一次最多收集 50000 个文件"));
            }
        }
    }
    let mut scanned = 0usize;
    while let Some(folder) = folders.pop_front() {
        if let Some(operation) = operation {
            operation.check_cancelled()?;
        }
        scanned += 1;
        let base_source = source_map
            .get(&folder.source_id)
            .ok_or_else(|| CoreError::invalid("选中项目缺少对应软件源"))?;
        let mut nested_source = base_source.clone();
        nested_source.share_url = folder.url.clone();
        let mut browser = Browser::open(
            nested_source,
            LibraryTransport::build(policy.clone())?,
            limiter.clone(),
        )?;
        let mut first_folder_count = 0;
        // Golden 1.8 parity: the directory walk has no arbitrary page ceiling.
        // It ends on `!has_more`, and an empty or repeated page that still
        // advertises more is an incomplete, retryable error instead.
        let mut progress = PageProgress::new();
        let mut page = 1u32;
        loop {
            let listing = browser.browse_page_with_constraints(page, operation, None)?;
            if page == 1 {
                first_folder_count = listing.api_folder_count;
            }
            let page_keys = listing
                .items
                .iter()
                .map(|item| item.url.clone())
                .collect::<Vec<_>>();
            let empty_page = listing.items.is_empty();
            let has_more = listing.has_more;
            for item in listing.items {
                if item.is_folder {
                    if recursive {
                        enqueue_folder(&mut folders, &mut folder_keys, item);
                    }
                } else {
                    add_file(&mut files, &mut file_keys, item);
                    if files.len() > MAX_COLLECT_FILES {
                        return Err(CoreError::remote("文件数量超过 50000 个，停止展开", false));
                    }
                }
            }
            let progressed = progress.observe(&page_keys);
            if directory_page_stalled(has_more, empty_page, page, progressed) {
                return Err(incomplete_pagination_error());
            }
            if !has_more {
                break;
            }
            page = page.saturating_add(1);
        }
        if first_folder_count >= PAGE_SIZE {
            let mut folder_progress = PageProgress::new();
            let mut page = 2u32;
            loop {
                let (items, raw_count) =
                    browser.folder_page_with_constraints(page, operation, None)?;
                let page_keys = items
                    .iter()
                    .map(|item| item.url.clone())
                    .collect::<Vec<_>>();
                let empty_page = items.is_empty();
                for item in items.into_iter().filter(|_| recursive) {
                    enqueue_folder(&mut folders, &mut folder_keys, item);
                }
                let progressed = folder_progress.observe(&page_keys);
                let has_more = raw_count >= PAGE_SIZE;
                if directory_page_stalled(has_more, empty_page, page, progressed) {
                    return Err(incomplete_pagination_error());
                }
                if !has_more {
                    break;
                }
                page = page.saturating_add(1);
            }
        }
    }
    Ok(LibraryCollectResult {
        files,
        folders_scanned: scanned,
    })
}

pub(crate) fn validate_source(source: &LibrarySource) -> CoreResult<()> {
    static SOURCE_ID: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"^[a-z][A-Za-z0-9_-]{1,4095}$").expect("source id regex is valid")
    });
    if !SOURCE_ID.is_match(&source.source_id) {
        return Err(CoreError::invalid("sourceId 格式无效"));
    }
    if source.title.chars().count() > 80 || source.title.chars().any(char::is_control) {
        return Err(CoreError::invalid("软件源标题格式无效"));
    }
    if source.password.chars().count() > 64 || source.password.chars().any(char::is_control) {
        return Err(CoreError::invalid("软件源密码格式无效"));
    }
    Ok(())
}

fn validate_collect_item(item: &LibraryItem, policy: &SecurityPolicy) -> CoreResult<()> {
    if item.source_id.chars().count() > 64
        || item.source_id.chars().any(char::is_control)
        || item.title.chars().count() > 512
        || item.title.chars().any(char::is_control)
        || item.url.len() > 4_096
        || item.share_url.len() > 4_096
        || item.description.chars().count() > 4_096
    {
        return Err(CoreError::invalid("选中项目字段过长或格式无效"));
    }
    if item.url.trim().is_empty() || validate_page_url(&item.url, policy).is_err() {
        return Err(CoreError::invalid("选中项目地址不受信任"));
    }
    Ok(())
}

fn enqueue_folder(
    queue: &mut VecDeque<LibraryItem>,
    keys: &mut HashSet<String>,
    item: LibraryItem,
) {
    if item.url.is_empty() {
        return;
    }
    let target = parse_folder_target(&item.url);
    let key = format!(
        "{}\n{}\n{}",
        item.source_id, target.root_url, target.folder_id
    );
    if keys.insert(key) {
        queue.push_back(item);
    }
}

fn add_file(files: &mut Vec<LibraryItem>, keys: &mut HashSet<String>, item: LibraryItem) {
    let key = if item.share_url.is_empty() {
        &item.url
    } else {
        &item.share_url
    };
    if !key.is_empty() && keys.insert(key.clone()) {
        files.push(item);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
        thread,
        time::Duration,
    };

    use super::*;

    fn source(origin: &str, password: &str) -> LibrarySource {
        LibrarySource {
            source_id: "one".to_owned(),
            title: "测试库".to_owned(),
            share_url: format!("{origin}/source"),
            password: password.to_owned(),
        }
    }

    #[test]
    fn plus_current_java_template_pacing_matches_rust_policy() {
        let plus_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../../lanzouplus-public/app/src/main/java/cc/nkbr/lanzouplus/LanzouCore.java",
        );
        if !plus_path.exists() {
            return;
        }
        let plus = std::fs::read_to_string(plus_path).unwrap();

        for marker in [
            "MINIMAL_ANDROID_INITIAL_PAGE_INTERVAL_MS=520",
            "MINIMAL_ANDROID_NEXT_PAGE_INTERVAL_MS=320",
            "MINIMAL_DESKTOP_INITIAL_PAGE_INTERVAL_MS=560",
            "MINIMAL_DESKTOP_NEXT_PAGE_INTERVAL_MS=360",
            "CLASSIC_REFLOW_ANDROID_INITIAL_PAGE_INTERVAL_MS=560",
            "CLASSIC_REFLOW_ANDROID_NEXT_PAGE_INTERVAL_MS=360",
            "CLASSIC_ANDROID_INITIAL_PAGE_INTERVAL_MS=520",
            "CLASSIC_ANDROID_NEXT_PAGE_INTERVAL_MS=320",
            "CLASSIC_DESKTOP_INITIAL_PAGE_INTERVAL_MS=520",
            "CLASSIC_DESKTOP_NEXT_PAGE_INTERVAL_MS=320",
            "UNKNOWN_INITIAL_PAGE_INTERVAL_MS=640",
            "UNKNOWN_NEXT_PAGE_INTERVAL_MS=420",
            "MAX_PAGE_INTERVAL_MS=4200",
        ] {
            assert!(
                plus.contains(marker),
                "Plus pacing marker drifted: {marker}"
            );
        }

        assert_eq!(
            template_initial_ms(
                DirectoryAgent::Android,
                html::PageTemplate::Minimal,
                html::PageTemplate::Minimal,
            ),
            520
        );
        assert_eq!(
            template_initial_ms(
                DirectoryAgent::Android,
                html::PageTemplate::Minimal,
                html::PageTemplate::Classic,
            ),
            560
        );
        assert_eq!(
            template_initial_ms(
                DirectoryAgent::Desktop,
                html::PageTemplate::Minimal,
                html::PageTemplate::Unknown,
            ),
            560
        );
        assert_eq!(
            template_next_ms(
                DirectoryAgent::Android,
                html::PageTemplate::Minimal,
                html::PageTemplate::Minimal,
            ),
            320
        );
        assert_eq!(
            template_next_ms(
                DirectoryAgent::Android,
                html::PageTemplate::Minimal,
                html::PageTemplate::Classic,
            ),
            360
        );
        assert_eq!(
            template_next_ms(
                DirectoryAgent::Desktop,
                html::PageTemplate::Minimal,
                html::PageTemplate::Unknown,
            ),
            360
        );
        assert_eq!(
            template_initial_ms(
                DirectoryAgent::Android,
                html::PageTemplate::Classic,
                html::PageTemplate::Unknown,
            ),
            520
        );
        assert_eq!(
            template_next_ms(
                DirectoryAgent::Desktop,
                html::PageTemplate::Classic,
                html::PageTemplate::Unknown,
            ),
            320
        );
        assert_eq!(
            template_initial_ms(
                DirectoryAgent::Android,
                html::PageTemplate::Unknown,
                html::PageTemplate::Unknown,
            ),
            UNKNOWN_INITIAL_INTERVAL_MS
        );
        assert_eq!(
            template_next_ms(
                DirectoryAgent::Android,
                html::PageTemplate::Unknown,
                html::PageTemplate::Unknown,
            ),
            UNKNOWN_NEXT_INTERVAL_MS
        );
    }

    #[test]
    fn test_page_progress_continues_past_the_legacy_hundred_page_ceiling() {
        let mut progress = PageProgress::new();
        for page in 0..250u32 {
            let keys = vec![format!("item-{page}")];
            assert!(
                progress.observe(&keys),
                "paging must not stop at an arbitrary page ceiling (page {page})"
            );
        }
    }

    #[test]
    fn test_page_progress_stops_on_an_identical_repeated_page() {
        let mut progress = PageProgress::new();
        let keys = vec!["a".to_owned(), "b".to_owned()];
        assert!(progress.observe(&keys));
        // The mirror replayed the same page while still advertising has_more.
        assert!(!progress.observe(&keys));
    }

    #[test]
    fn test_page_progress_uses_golden_size_and_edge_fingerprint() {
        let mut progress = PageProgress::new();
        assert!(progress.observe(&["a".to_owned(), "b".to_owned(), "c".to_owned()]));
        // Same size and same edge urls as a page already observed: the golden
        // fingerprint treats it as a repeated page even if the middle differs.
        assert!(!progress.observe(&["a".to_owned(), "x".to_owned(), "c".to_owned()]));
        // A different page size is a new fingerprint and keeps paging alive.
        assert!(progress.observe(&["d".to_owned()]));
        // An empty page is never progress.
        assert!(!progress.observe(&[]));
    }

    #[test]
    fn test_directory_page_stall_decision_matches_golden_java_semantics() {
        // `has_more == false` is always a clean completion, even for an empty or
        // repeated page: the server no longer promises another page.
        assert!(!directory_page_stalled(false, true, 1, false));
        assert!(!directory_page_stalled(false, false, 1, true));
        assert!(!directory_page_stalled(false, false, 2, false));
        // An empty page that still advertises more is incomplete on any page.
        assert!(directory_page_stalled(true, true, 1, false));
        assert!(directory_page_stalled(true, true, 3, false));
        // Page 1 with content is progress and keeps the walk alive.
        assert!(!directory_page_stalled(true, false, 1, true));
        // A repeated page fingerprint after page 1 contradicts `has_more`.
        assert!(directory_page_stalled(true, false, 2, false));
        // A genuinely new page keeps walking.
        assert!(!directory_page_stalled(true, false, 2, true));
    }

    #[test]
    fn test_collect_reports_stalled_directory_page_as_incomplete_retryable_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut connections = Vec::new();
            while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                let (stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("mock listener failed: {error}"),
                };
                connections.push(thread::spawn(move || {
                    let mut stream = stream;
                    let request = read_request(&mut stream);
                    let first_line = request.lines().next().unwrap_or_default();
                    if first_line.is_empty() {
                        return;
                    }
                    let body = if first_line.starts_with("GET /source ") {
                        r#"<title>停滞目录</title><script>url:'/filemoreajax.php?file=9';var t='x';const data={'t':t,'uid':'1'};</script>"#.to_owned()
                    } else if first_line.starts_with("POST /filemoreajax.php") {
                        // The hostile mirror replays the identical full page on
                        // every `pg`, so page 2 advertises `hasMore` but adds
                        // nothing new.
                        let items = (0..PAGE_SIZE)
                            .map(|index| {
                                format!(r#"{{"id":"file-{index}","name_all":"文件{index}.apk"}}"#)
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        format!(r#"{{"zt":1,"text":[{items}]}}"#)
                    } else {
                        panic!("unexpected mock request: {first_line}");
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        if first_line.starts_with("GET ") { "text/html" } else { "application/json" },
                        body.len(),
                        body
                    );
                    stream.write_all(response.as_bytes()).unwrap();
                }));
            }
            for connection in connections {
                connection.join().unwrap();
            }
        });

        let root = LibraryItem {
            source_id: "one".to_owned(),
            title: "停滞目录".to_owned(),
            url: format!("{origin}/source"),
            share_url: format!("{origin}/source"),
            is_folder: true,
            ..LibraryItem::default()
        };
        let error = collect(
            vec![root],
            vec![source(&origin, "")],
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap_err();
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();

        assert_eq!(error.code, "remote_error");
        assert_eq!(error.message, INCOMPLETE_PAGINATION_MESSAGE);
        assert!(error.retriable);
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        let mut expected = None;
        loop {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let header_len = header_end + 4;
                if expected.is_none() {
                    let headers = String::from_utf8_lossy(&bytes[..header_len]);
                    let content_length = headers.lines().find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    });
                    expected = Some(header_len + content_length.unwrap_or(0));
                }
                if bytes.len() >= expected.unwrap_or(header_len) {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn test_catalog_generated_source_ids_accept_encoded_length_and_case() {
        let source = LibrarySource {
            source_id: format!("catalog_{}", "Ab9_Zx".repeat(20)),
            title: "目录".to_owned(),
            share_url: "https://example.invalid/folder".to_owned(),
            password: String::new(),
        };
        assert!(validate_source(&source).is_ok());
        let mut invalid = source;
        invalid.source_id.push(':');
        assert!(validate_source(&invalid).is_err());
        invalid.source_id = format!("a{}", "x".repeat(4095));
        assert!(validate_source(&invalid).is_ok());
        invalid.source_id.push('x');
        assert!(validate_source(&invalid).is_err());
        invalid.source_id = "item:token".into();
        assert!(validate_source(&invalid).is_err());
        invalid.source_id = "https://github.com/owner/repo".into();
        assert!(validate_source(&invalid).is_err());
    }

    #[test]
    fn test_browse_mock_contract_posts_password_and_maps_page() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let text = read_request(&mut stream);
                let body = if index == 0 {
                    r#"<title>测试软件库</title><script>url:'/filemoreajax.php?file=9';var t='x';const data={'t':t,'uid':'1'};</script>"#.to_owned()
                } else {
                    assert!(text.contains("pwd=secret"));
                    r#"{"zt":1,"text":[{"id":"app1","name_all":"工具.apk","size":"1 M"}]}"#
                        .to_owned()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    if index == 0 { "text/html" } else { "application/json" },
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let folder = browse(
            source(&origin, "secret"),
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        assert_eq!(folder.title, "测试软件库");
        assert_eq!(folder.items.len(), 1);
        assert_eq!(folder.items[0].source_id, "one");
        assert_eq!(
            folder.kind,
            super::super::model::LibrarySourceKind::SingleSoftware
        );
        let json = serde_json::to_string(&folder).unwrap();
        assert!(!json.contains("secret"));
        assert!(!json.to_ascii_lowercase().contains("password"));
        server.join().unwrap();
    }

    #[test]
    fn test_browse_single_file_share_returns_one_real_software_item_without_posting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            assert!(request.starts_with("GET /s/tool "));
            let body = r#"<title>工具.apk - 蓝奏云</title>
                <meta property="og:image" content="https://image.dmpdmp.com/image/ico/tool.png">
                <div class="appfile"><div id="filenajax">工具.apk</div>
                <span class="filesize">3 M</span><div class="appdes">真实简介</div>
                <a id="downurl" href="/tp/tool">下载</a></div><time>2026-07-15</time>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let mut single = source(&origin, "never-serialize");
        single.share_url = format!("{origin}/s/tool");

        let folder = browse(
            single,
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();

        assert_eq!(folder.title, "工具.apk");
        // A single-file page without a real author must not borrow the software
        // name as the publisher, and its icon stays the software icon only.
        assert_eq!(folder.publisher, "");
        assert_eq!(folder.avatar_url, "");
        assert_eq!(folder.description, "真实简介");
        assert_eq!(
            folder.kind,
            super::super::model::LibrarySourceKind::SingleSoftware
        );
        assert!(!folder.has_more);
        assert!(!folder.remote_search);
        assert_eq!(folder.items.len(), 1);
        assert_eq!(folder.items[0].title, "工具.apk");
        assert_eq!(folder.items[0].share_url, format!("{origin}/s/tool"));
        assert_eq!(folder.items[0].size, "3 M");
        assert_eq!(folder.items[0].time, "2026-07-15");
        assert_eq!(folder.items[0].description, "真实简介");
        assert_eq!(
            folder.items[0].icon_url,
            "https://image.dmpdmp.com/image/ico/tool.png"
        );
        assert!(!folder.items[0].is_folder);
        let json = serde_json::to_string(&folder).unwrap();
        assert!(!json.contains("never-serialize"));
        assert!(!json.to_ascii_lowercase().contains("password"));
        server.join().unwrap();
    }

    #[test]
    fn test_browse_single_file_description_resolves_relative_links_after_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                if index == 0 {
                    assert!(request.starts_with("GET /s/tool "));
                    stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /redirect/final/tool\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    ).unwrap();
                } else {
                    assert!(request.starts_with("GET /redirect/final/tool "));
                    let body = r#"<title>工具.apk - 蓝奏云</title><div id="filenajax">工具.apk</div><div class="appdes">官方说明<br><a href="../docs/readme?x=1&amp;y=2">帮助</a></div>"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).unwrap();
                }
            }
        });
        let mut single = source(&origin, "");
        single.share_url = format!("{origin}/s/tool");
        let folder = browse(
            single,
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        let expected = format!("官方说明\n帮助 {origin}/redirect/docs/readme?x=1&y=2");
        assert_eq!(folder.description, expected);
        assert_eq!(folder.items.len(), 1);
        assert_eq!(folder.items[0].description, expected);
        assert_eq!(
            folder.items[0].share_url,
            format!("{origin}/redirect/final/tool")
        );
        server.join().unwrap();
    }

    #[test]
    fn test_browse_directory_description_resolves_relative_links_after_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                if index == 0 {
                    assert!(request.starts_with("GET /source "));
                    stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /redirect/deep/folder\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                } else {
                    let body = if index == 1 {
                        assert!(request.starts_with("GET /redirect/deep/folder "));
                        r#"<title>目录 - 蓝奏云</title>
                        <div class="folder-des">目录简介：工具&amp;配置<br><a href="../docs/readme?x=1&amp;y=2">使用指南</a></div>
                        <div id="info"><a href="/save">保存</a></div>
                        <script>url:'/filemoreajax.php?file=9';var t='x';const data={'t':t,'uid':'1'};</script>"#
                    } else {
                        assert!(request.starts_with("POST /filemoreajax.php?file=9 "));
                        r#"{"zt":1,"text":[{"id":"app","name_all":"工具.apk"}]}"#
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        if index == 1 { "text/html" } else { "application/json" },
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).unwrap();
                }
            }
        });
        let folder = browse(
            source(&origin, ""),
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        assert_eq!(
            folder.description,
            format!("工具&配置\n使用指南 {origin}/redirect/docs/readme?x=1&y=2")
        );
        assert_eq!(folder.items.len(), 1);
        assert_eq!(folder.items[0].title, "工具.apk");
        server.join().unwrap();
    }

    #[test]
    fn test_browse_single_file_share_keeps_real_author_and_software_icon_separate() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _request = read_request(&mut stream);
            let body = r#"<title>软件库优化版.apk - 蓝奏云</title>
                <link rel="shortcut icon" href="https://images.bakstotre.com/assets/favicon.ico">
                <div class="user-top"><div class="user-ico"><div class="user-ico-img" style="background:url(https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg?x-oss-process=image/auto-orient,1/resize,m_fill,w_100,h_100/format,png);background-size:100%;"></div></div>
                <div class="user-name">nekobyran</div></div>
                <div class="appfile"><div class="appico" style="background:url(https://image.dmpdmp.com/image/ico/2026/02/25/275835558-17.png);background-size:100%;"></div>
                <div class="appname">软件库优化版.apk</div>
                <span class="filesize">2.7 M</span><div class="appdes">更新日志</div>
                <a id="downurl" href="/tp/tool">下载</a></div>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let mut single = source(&origin, "");
        single.share_url = format!("{origin}/s/tool");

        let folder = browse(
            single,
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();

        assert_eq!(folder.title, "软件库优化版.apk");
        assert_eq!(folder.publisher, "nekobyran");
        assert_eq!(
            folder.avatar_url,
            "https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg?x-oss-process=image/auto-orient,1/resize,m_fill,w_100,h_100/format,png"
        );
        assert_eq!(folder.items.len(), 1);
        assert_eq!(
            folder.items[0].icon_url,
            "https://image.dmpdmp.com/image/ico/2026/02/25/275835558-17.png"
        );
        assert_ne!(folder.avatar_url, folder.items[0].icon_url);
        server.join().unwrap();
    }

    #[test]
    fn test_collect_keeps_files_without_sources_and_rejects_unknown_folder_source() {
        let file = LibraryItem {
            source_id: "one".to_owned(),
            title: "one.apk".to_owned(),
            url: "https://www.lanzoux.com/a".to_owned(),
            ..LibraryItem::default()
        };
        let result = collect(
            vec![file.clone()],
            vec![],
            SecurityPolicy::Production,
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        assert_eq!(result.files, vec![file]);

        let folder = LibraryItem {
            is_folder: true,
            ..result.files[0].clone()
        };
        assert!(collect(
            vec![folder],
            vec![],
            SecurityPolicy::Production,
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .is_err());

        let untrusted_file = LibraryItem {
            source_id: "one".to_owned(),
            title: "advertisement.apk".to_owned(),
            url: "https://evil.example/advertisement.apk".to_owned(),
            ..LibraryItem::default()
        };
        let error = collect(
            vec![untrusted_file],
            vec![],
            SecurityPolicy::Production,
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_argument");
        assert_eq!(error.message, "选中项目地址不受信任");
    }

    #[test]
    fn test_browse_error_with_access_code_uses_fixed_safe_message() {
        let error = CoreError::remote("first=alpha second=bravo", false);
        let redacted = sanitize_access_code_error(error, true);
        assert_eq!(
            redacted.message,
            super::super::security::ACCESS_CODE_REMOTE_ERROR
        );
    }

    #[test]
    fn test_source_profile_matches_current_template_interval_matrix() {
        let unknown = SourceProfile::default();
        assert_eq!(unknown.interval_ms(DirectoryAgent::Android, 1), 640);
        assert_eq!(unknown.interval_ms(DirectoryAgent::Android, 2), 420);
        assert_eq!(unknown.interval_ms(DirectoryAgent::Desktop, 1), 640);
        assert_eq!(unknown.interval_ms(DirectoryAgent::Desktop, 2), 420);

        let mut minimal = SourceProfile::default();
        minimal.observe_template(DirectoryAgent::Android, html::PageTemplate::Minimal);
        minimal.observe_template(DirectoryAgent::Desktop, html::PageTemplate::Minimal);
        assert_eq!(minimal.interval_ms(DirectoryAgent::Android, 1), 520);
        assert_eq!(minimal.interval_ms(DirectoryAgent::Android, 2), 320);
        assert_eq!(minimal.interval_ms(DirectoryAgent::Desktop, 1), 560);
        assert_eq!(minimal.interval_ms(DirectoryAgent::Desktop, 2), 360);

        let mut classic = SourceProfile::default();
        classic.observe_template(DirectoryAgent::Android, html::PageTemplate::Classic);
        classic.observe_template(DirectoryAgent::Desktop, html::PageTemplate::Classic);
        assert_eq!(classic.interval_ms(DirectoryAgent::Android, 1), 520);
        assert_eq!(classic.interval_ms(DirectoryAgent::Android, 2), 320);
        assert_eq!(classic.interval_ms(DirectoryAgent::Desktop, 1), 520);
        assert_eq!(classic.interval_ms(DirectoryAgent::Desktop, 2), 320);

        let mut reflow = SourceProfile::default();
        reflow.observe_template(DirectoryAgent::Android, html::PageTemplate::Minimal);
        reflow.observe_template(DirectoryAgent::Desktop, html::PageTemplate::Classic);
        assert_eq!(reflow.interval_ms(DirectoryAgent::Android, 1), 560);
        assert_eq!(reflow.interval_ms(DirectoryAgent::Android, 2), 360);
    }

    #[test]
    fn test_source_profile_busy_backoff_is_isolated_by_ua_and_page_phase_and_caps() {
        let mut profile = SourceProfile::default();
        assert_eq!(profile.backoff_ms(DirectoryAgent::Android, 1), 1_280);
        assert_eq!(profile.backoff_ms(DirectoryAgent::Android, 1), 2_560);
        assert_eq!(profile.backoff_ms(DirectoryAgent::Android, 1), 4_200);
        assert_eq!(profile.interval_ms(DirectoryAgent::Android, 2), 420);
        assert_eq!(profile.interval_ms(DirectoryAgent::Desktop, 1), 640);
        assert_eq!(profile.backoff_ms(DirectoryAgent::Android, 2), 840);
        assert_eq!(profile.interval_ms(DirectoryAgent::Android, 1), 4_200);
    }

    #[test]
    fn test_collect_accepts_current_568_sources_and_rejects_more_than_4096() {
        let make_sources = |count: usize| {
            (0..count)
                .map(|index| LibrarySource {
                    source_id: format!("s{index}"),
                    title: format!("源 {index}"),
                    share_url: "https://www.lanzoux.com/source".to_owned(),
                    password: String::new(),
                })
                .collect::<Vec<_>>()
        };
        let policy = SecurityPolicy::Production;
        assert!(collect(
            Vec::new(),
            make_sources(568),
            policy.clone(),
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .is_ok());
        let error = collect(
            Vec::new(),
            make_sources(4_097),
            policy,
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap_err();
        assert_eq!(error.message, "软件源数量不能超过 4096 个");
    }

    #[test]
    fn test_browse_falls_back_to_desktop_and_learns_preference_for_source_key() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_requests = requests.clone();
        let server = thread::spawn(move || {
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let is_android = request.contains("Android 15");
                let is_get = request.starts_with("GET ");
                server_requests.lock().unwrap().push(format!(
                    "{}:{}",
                    if is_get { "GET" } else { "POST" },
                    if is_android { "android" } else { "desktop" }
                ));
                let body = if is_get {
                    r#"<title>双 UA</title><script>url:'/filemoreajax.php?file=9'</script>"#
                } else if is_android {
                    r#"{"zt":0,"info":"mobile layout unavailable"}"#
                } else {
                    r#"{"zt":1,"text":[{"id":"desktop-app","name_all":"桌面结果.apk"}]}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    if is_get { "text/html" } else { "application/json" },
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let first = browse(
            source(&origin, ""),
            1,
            policy.clone(),
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        let mut nested_source = source(&origin, "");
        nested_source.share_url = format!("{origin}/source#lanzou-folder=child&title=Nested");
        let second = browse(
            nested_source,
            1,
            policy,
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        assert_eq!(first.items[0].title, "桌面结果.apk");
        assert_eq!(second.items[0].title, "桌面结果.apk");
        server.join().unwrap();
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET:android",
                "POST:android",
                "GET:desktop",
                "POST:desktop",
                "GET:desktop",
                "POST:desktop",
            ]
        );
    }

    #[test]
    fn test_cancelled_share_returns_stable_safe_error_before_interface_parsing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _request = read_request(&mut stream);
            let body = "<html><main>文件 已取消分享，无法访问</main></html>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let error = browse(
            source(&origin, "secret"),
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(error.code, "share_cancelled");
        assert_eq!(error.message, "分享已取消");
        assert!(!error.retriable);
        assert!(!error.message.contains("secret"));
    }

    #[test]
    fn test_password_gate_detection_is_terminal_and_template_specific() {
        assert!(is_password_required_page(
            r#"<form id="pwdload"><input type="password" name="pwd"><p>请输入访问密码</p></form>"#
        ));
        assert!(is_password_required_page(
            r#"<div id="passwddiv">请输入提取码</div>"#
        ));
        assert!(!is_password_required_page(
            r#"<script>url:'/filemoreajax.php?file=9'; const passwordHint='设置访问码';</script>"#
        ));
        assert!(is_terminal_source_error(&CoreError::new(
            "password_required",
            "分享需要正确的访问码",
            false,
        )));
        assert!(!is_terminal_source_error(&CoreError::new(
            "share_cancelled",
            "分享已取消",
            false,
        )));
    }

    #[test]
    fn test_password_gate_page_returns_stable_code_without_ua_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _request = read_request(&mut stream);
            let body = r#"<form id="pwdload"><input type="password" name="pwd"><p>请输入访问密码</p></form>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let error = browse(
            source(&origin, "not-serialized"),
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(error.code, "password_required");
        assert_eq!(
            error.message,
            super::super::security::ACCESS_CODE_REMOTE_ERROR
        );
        assert!(!error.message.contains("not-serialized"));
    }

    #[test]
    fn test_directory_busy_response_learns_dynamic_backoff_for_same_ua_page_phase() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for index in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let _request = read_request(&mut stream);
                let body = if index == 0 {
                    r#"<link href="/assets/share/folder2.css"><link href="/assets/share/folder3.css"><div class="user-top"><div class="fileview"></div></div><script>url:'/filemoreajax.php?file=9'</script>"#
                } else if index < 3 {
                    r#"{"zt":4,"info":"busy"}"#
                } else {
                    r#"{"zt":1,"text":[{"id":"ok","name_all":"恢复.apk"}]}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    if index == 0 { "text/html" } else { "application/json" },
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let folder = browse(
            source(&origin, ""),
            1,
            SecurityPolicy::Test {
                origin: origin.clone(),
            },
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(folder.items[0].title, "恢复.apk");
        let key = source_profile_key(&format!("{origin}/source"));
        with_source_profile(&key, |profile| {
            assert_eq!(profile.interval_ms(DirectoryAgent::Android, 1), 2_240);
            assert_eq!(profile.interval_ms(DirectoryAgent::Android, 2), 360);
            assert_eq!(profile.interval_ms(DirectoryAgent::Desktop, 1), 640);
        });
    }

    #[test]
    fn test_probe_checks_both_user_agents_and_learns_richer_directory() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_requests = requests.clone();
        let server = thread::spawn(move || {
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let android = request.contains("Android 15");
                let get = request.starts_with("GET ");
                server_requests.lock().unwrap().push(format!(
                    "{}:{}",
                    if get { "GET" } else { "POST" },
                    if android { "android" } else { "desktop" }
                ));
                let body = if get {
                    r#"<title>探测库</title><script>url:'/filemoreajax.php?file=9'</script>"#
                } else if android {
                    r#"{"zt":1,"text":[{"id":"a","name_all":"安卓结果.apk"}]}"#
                } else {
                    r#"{"zt":1,"text":[{"id":"a","name_all":"共同.apk"},{"id":"b","name_all":"桌面独有.apk"}]}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    if get { "text/html" } else { "application/json" },
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let policy = SecurityPolicy::Test {
            origin: origin.clone(),
        };
        let result = probe(
            source(&origin, ""),
            policy.clone(),
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        assert_eq!(result.folder.items.len(), 2);
        assert_eq!(result.folder.items[1].title, "桌面独有.apk");

        let learned = browse(
            source(&origin, ""),
            1,
            policy,
            Arc::new(RateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        assert_eq!(learned.items.len(), 2);
        server.join().unwrap();
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET:android",
                "POST:android",
                "GET:desktop",
                "POST:desktop",
                "GET:desktop",
                "POST:desktop",
            ]
        );
    }

    #[test]
    fn test_source_profile_store_evicts_oldest_deterministically_without_dropping_current_key() {
        let mut store = SourceProfileStore::default();
        for index in 0..MAX_SOURCE_PROFILES {
            store.with_profile(&format!("source-{index}"), |_| {});
        }
        store.with_profile("source-0", |profile| {
            profile.android_template = html::PageTemplate::Classic;
        });
        store.with_profile("source-overflow", |_| {});

        assert_eq!(store.profiles.len(), MAX_SOURCE_PROFILES);
        assert!(store.profiles.contains_key("source-0"));
        assert!(store.profiles.contains_key("source-overflow"));
        assert!(!store.profiles.contains_key("source-1"));
        assert_eq!(
            store.profiles["source-0"].android_template,
            html::PageTemplate::Classic
        );
    }

    #[test]
    fn test_production_source_normalization_preserves_trusted_origin_and_share_identity() {
        let policy = SecurityPolicy::Production;
        assert_eq!(
            normalize_public_share_url(
                "http://share.LanZouB.com/path/to/source?ignored=yes#ordinary",
                &policy,
            )
            .unwrap(),
            "https://share.lanzoub.com/to/source"
        );
        assert_eq!(
            normalize_public_share_url(
                "https://cdn.laozouw.com/legacy#lanzou-folder=42&title=%E5%B7%A5%E5%85%B7",
                &policy,
            )
            .unwrap(),
            "https://cdn.laozouw.com/legacy#lanzou-folder=42&title=%E5%B7%A5%E5%85%B7"
        );
        assert_eq!(
            normalize_public_share_url("https://www。lanzouq．com/fullwidth", &policy).unwrap(),
            "https://www.lanzouq.com/fullwidth"
        );
    }

    #[test]
    fn test_production_source_normalization_rejects_unsafe_or_non_share_inputs() {
        let policy = SecurityPolicy::Production;
        for value in [
            "https://evil-lanzouw.com/source",
            "https://www.lanzouxx.com/source",
            "https://user@www.lanzouw.com/source",
            "https://www.lanzoux.com:443/source",
            "https://www.lanzoux.com/",
            "ftp://www.lanzouw.com/source",
        ] {
            assert!(
                normalize_public_share_url(value, &policy).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn test_source_normalization_leaves_test_policy_mock_url_unchanged() {
        let original = source("http://127.0.0.1:34567", "");
        let normalized = normalize_source_for_policy(
            original.clone(),
            &SecurityPolicy::Test {
                origin: "http://127.0.0.1:34567".to_owned(),
            },
        )
        .unwrap();
        assert_eq!(normalized.share_url, original.share_url);
    }
}
