use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use once_cell::sync::Lazy;
use reqwest::Url;

use crate::error::{CoreError, CoreResult};

use super::session::{
    ANDROID_USER_AGENT, DESKTOP_EDGE_USER_AGENT, DESKTOP_USER_AGENT, MOBILE_FIREFOX_USER_AGENT,
    MOBILE_HUAWEI_USER_AGENT,
};

const MAX_PROFILE_ENTRIES: usize = 512;

static ROUTE_RANDOM_COUNTER: AtomicU64 = AtomicU64::new(1);

fn route_random_seed() -> u64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    let counter = ROUTE_RANDOM_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut value = time ^ counter.rotate_left(17) ^ (u64::from(std::process::id()) << 32);
    value ^= value >> 12;
    value ^= value << 25;
    value ^= value >> 27;
    value.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

fn random_lanzou_origin(suffix: char) -> String {
    let mut seed = route_random_seed();
    let mut prefix = [b'a'; 5];
    for byte in &mut prefix {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        seed = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
        *byte = b'a' + (seed % 26) as u8;
    }
    let prefix = std::str::from_utf8(&prefix).expect("generated route prefix must be ASCII");
    format!("https://{prefix}.lanzou{suffix}.com")
}

fn is_lanzouw_origin(value: &str) -> bool {
    Url::parse(value)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "lanzouw.com" || host.ends_with(".lanzouw.com"))
}

// Parked suffixes (lanzoua/d/s/z) and the dead bare host are dropped; every entry
// below returns the real share page in the current native release.
const RANDOM_AUTO_SUFFIXES: &[char] = &['x', 'p', 'l', 'o', 'q', 'i', 'm', 'k'];

fn random_auto_suffix() -> char {
    let seed = route_random_seed() as usize;
    RANDOM_AUTO_SUFFIXES[seed % RANDOM_AUTO_SUFFIXES.len()]
}

/// Canonical host: leads the first site-coverage round when no learned route exists.
const CANONICAL_ORIGIN: &str = "https://www.lanzoum.com";

const BASE_ORIGINS: &[&str] = &[
    "https://www.lanzoux.com",
    "https://wwc.lanzoux.com",
    "https://wwi.lanzoux.com",
    "https://wws.lanzoux.com",
    "https://www.lanzouw.com",
    "https://wwc.lanzouw.com",
    "https://www.lanzoum.com",
    "https://www.lanzouq.com",
    "https://www.lanzoul.com",
    "https://www.lanzouo.com",
    "https://www.lanzouu.com",
    "https://www.lanzouv.com",
    "https://www.lanzoub.com",
    "https://www.lanzouc.com",
    "https://www.lanzoue.com",
    "https://www.lanzouf.com",
    "https://www.lanzoug.com",
    "https://www.lanzouh.com",
    "https://www.lanzouj.com",
    "https://www.lanzouk.com",
    "https://www.lanzout.com",
    "https://www.lanzoui.com",
    "https://www.lanzoup.com",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NetworkScope {
    FileList,
    DirectorySearch,
    ApiSearch,
    Direct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum UserAgentProfile {
    MobileChrome,
    DesktopChrome,
    DesktopEdge,
    MobileHuawei,
    MobileFirefox,
}

impl UserAgentProfile {
    pub(crate) const ALL: [Self; 5] = [
        Self::MobileChrome,
        Self::DesktopChrome,
        Self::DesktopEdge,
        Self::MobileHuawei,
        Self::MobileFirefox,
    ];

    pub(crate) fn user_agent(self) -> &'static str {
        match self {
            Self::MobileChrome => ANDROID_USER_AGENT,
            Self::DesktopChrome => DESKTOP_USER_AGENT,
            Self::DesktopEdge => DESKTOP_EDGE_USER_AGENT,
            Self::MobileHuawei => MOBILE_HUAWEI_USER_AGENT,
            Self::MobileFirefox => MOBILE_FIREFOX_USER_AGENT,
        }
    }

    pub(crate) fn is_desktop(self) -> bool {
        matches!(self, Self::DesktopChrome | Self::DesktopEdge)
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::MobileChrome => "mobile-chrome",
            Self::DesktopChrome => "desktop-chrome",
            Self::DesktopEdge => "desktop-edge",
            Self::MobileHuawei => "mobile-huawei",
            Self::MobileFirefox => "mobile-firefox",
        }
    }
}

/// Lanzou site root such as `lanzouX.com`; every mirror under one root shares the
/// same UA families, so routing groups and budgets are keyed by this value.
fn lanzou_site_of_host(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || labels.last() != Some(&"com") {
        return None;
    }
    let stem = labels[labels.len() - 2];
    let bytes = stem.as_bytes();
    if bytes.len() == 7
        && stem.starts_with("lanzou")
        && bytes[6].is_ascii_lowercase()
        && bytes[6].is_ascii_alphabetic()
    {
        Some(format!("{stem}.com"))
    } else {
        None
    }
}

fn origin_site(origin: &str) -> String {
    Url::parse(origin)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase()))
        .and_then(|host| lanzou_site_of_host(&host))
        .unwrap_or_else(|| origin.to_ascii_lowercase())
}

/// Exact normalized Lanzou host. WAF cookies and blocks are host-scoped, so a
/// challenge on `www.lanzoum.com` must not park every mirror under `lanzoum.com`.
fn url_host(value: &str) -> Option<String> {
    let host = Url::parse(value)
        .ok()
        .and_then(|url| url.host_str().map(|host| {
            host.trim_end_matches('.').to_ascii_lowercase()
        }))?;
    lanzou_site_of_host(&host).map(|_| host)
}

/// WAF challenges escalate when the same site is hammered with new routes, so a
/// site that answered with a slider shell is parked for a short cooldown. The
/// user verifying once (and importing the cookie) clears it immediately.
const CHALLENGE_COOLDOWN: Duration = Duration::from_secs(120);

static CHALLENGED_SITES: Lazy<Mutex<HashMap<String, Instant>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

pub(crate) fn mark_challenged(value: &str) {
    let Some(host) = url_host(value) else {
        return;
    };
    CHALLENGED_SITES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(host, Instant::now());
}

pub(crate) fn clear_challenged_host(host: &str) {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if lanzou_site_of_host(&host).is_none() {
        return;
    }
    CHALLENGED_SITES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&host);
}

fn site_is_challenged(origin: &str) -> bool {
    let Some(host) = url_host(origin) else {
        return false;
    };
    let mut sites = CHALLENGED_SITES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match sites.get(&host) {
        Some(at) if at.elapsed() < CHALLENGE_COOLDOWN => true,
        Some(_) => {
            sites.remove(&host);
            false
        }
        None => false,
    }
}

/// Domain/UA family compatibility measured on the current native catalog.
/// `lanzoum` serves mobile only, `lanzouq` only Android Chrome, `lanzoui`/`lanzoup`
/// only desktop, and `lanzouo` rejects mobile Firefox.
fn origin_supports_agent(origin: &str, agent: UserAgentProfile) -> bool {
    match origin_site(origin).as_str() {
        "lanzoum.com" => !agent.is_desktop(),
        "lanzouq.com" => matches!(
            agent,
            UserAgentProfile::MobileChrome | UserAgentProfile::MobileHuawei
        ),
        "lanzoui.com" | "lanzoup.com" => agent.is_desktop(),
        "lanzouo.com" => agent != UserAgentProfile::MobileFirefox,
        _ => true,
    }
}

/// Round-robin across site groups so the first round covers every site at least
/// once and one site's mirrors can never consume the whole retry budget before a
/// different site is tried.
fn interleave_candidates(
    origins: &[String],
    agents: &[UserAgentProfile],
) -> Vec<(String, UserAgentProfile)> {
    let mut site_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for origin in origins {
        let site = origin_site(origin);
        let group = groups.entry(site.clone()).or_default();
        if group.is_empty() {
            site_order.push(site);
        }
        if !group.contains(origin) {
            group.push(origin.clone());
        }
    }
    let mut queues: Vec<VecDeque<(String, UserAgentProfile)>> = site_order
        .iter()
        .map(|site| {
            let mut queue = VecDeque::new();
            for origin in &groups[site] {
                for agent in agents.iter().copied() {
                    if origin_supports_agent(origin, agent) {
                        queue.push_back((origin.clone(), agent));
                    }
                }
            }
            queue
        })
        .collect();
    let mut output = Vec::new();
    loop {
        let mut progressed = false;
        for queue in queues.iter_mut() {
            if let Some(pair) = queue.pop_front() {
                output.push(pair);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    output
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RouteCandidate {
    pub(crate) url: String,
    pub(crate) origin: String,
    pub(crate) agent: UserAgentProfile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RoutePreference {
    origin: String,
    agent: UserAgentProfile,
}

#[derive(Default)]
struct ProfileStore {
    preferred: HashMap<(String, NetworkScope), RoutePreference>,
    recency: VecDeque<(String, NetworkScope)>,
}

impl ProfileStore {
    fn get(&mut self, key: &(String, NetworkScope)) -> Option<RoutePreference> {
        let value = self.preferred.get(key).cloned();
        if value.is_some() {
            self.touch(key);
        }
        value
    }

    fn put(&mut self, key: (String, NetworkScope), value: RoutePreference) {
        if self.preferred.contains_key(&key) {
            self.preferred.insert(key.clone(), value);
            self.touch(&key);
            return;
        }
        while self.preferred.len() >= MAX_PROFILE_ENTRIES {
            let Some(oldest) = self.recency.pop_front() else {
                break;
            };
            if self.preferred.remove(&oldest).is_some() {
                break;
            }
        }
        self.preferred.insert(key.clone(), value);
        self.recency.push_back(key);
    }

    fn touch(&mut self, key: &(String, NetworkScope)) {
        if let Some(index) = self.recency.iter().position(|candidate| candidate == key) {
            self.recency.remove(index);
        }
        self.recency.push_back(key.clone());
    }
}

static PROFILES: Lazy<Mutex<ProfileStore>> = Lazy::new(|| Mutex::new(ProfileStore::default()));

fn source_key(value: &str) -> CoreResult<String> {
    let mut parsed = Url::parse(value).map_err(|_| CoreError::invalid("分享链接格式无效"))?;
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

fn route_url(value: &str) -> CoreResult<String> {
    let mut parsed = Url::parse(value).map_err(|_| CoreError::invalid("分享链接格式无效"))?;
    if parsed
        .fragment()
        .is_none_or(|fragment| !fragment.starts_with("lanzou-folder="))
    {
        parsed.set_fragment(None);
    }
    Ok(parsed.to_string())
}

fn route_origin(value: &str) -> CoreResult<String> {
    let parsed = Url::parse(value).map_err(|_| CoreError::invalid("分享链接格式无效"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| CoreError::invalid("分享链接缺少主机"))?;
    let mut origin = format!("{}://{}", parsed.scheme(), host);
    if let Some(port) = parsed.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Ok(origin)
}

fn route_on_origin(value: &str, origin: &str) -> CoreResult<String> {
    let source = Url::parse(value).map_err(|_| CoreError::invalid("分享链接格式无效"))?;
    let base = Url::parse(origin).map_err(|_| CoreError::invalid("基础链接格式无效"))?;
    let host = base
        .host_str()
        .ok_or_else(|| CoreError::invalid("基础链接缺少主机"))?;
    let mut routed = source;
    routed
        .set_scheme(base.scheme())
        .map_err(|_| CoreError::invalid("基础链接协议无效"))?;
    routed
        .set_host(Some(host))
        .map_err(|_| CoreError::invalid("基础链接主机无效"))?;
    routed
        .set_port(base.port())
        .map_err(|_| CoreError::invalid("基础链接端口无效"))?;
    Ok(routed.to_string())
}

fn preference(value: &str, scope: NetworkScope) -> Option<RoutePreference> {
    let key = source_key(value).ok().map(|value| (value, scope))?;
    PROFILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
}

pub(crate) fn preferred_agents(value: &str, scope: NetworkScope) -> Vec<UserAgentProfile> {
    let preferred = preference(value, scope).map(|value| value.agent);
    let mut agents = Vec::with_capacity(UserAgentProfile::ALL.len());
    if let Some(preferred) = preferred {
        agents.push(preferred);
    }
    for candidate in UserAgentProfile::ALL {
        if !agents.contains(&candidate) {
            agents.push(candidate);
        }
    }
    agents
}

fn rotate_candidate_origins(origins: &mut [String]) {
    if origins.len() < 2 {
        return;
    }
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos() as usize)
        .unwrap_or(0);
    let shift = seed % origins.len();
    origins.rotate_left(shift);
}

fn preferred_origins(value: &str, scope: NetworkScope) -> CoreResult<Vec<String>> {
    let routed = route_url(value)?;
    let current = route_origin(&routed)?;
    let preferred = preference(value, scope).map(|value| value.origin);
    let mut fixed = Vec::with_capacity(3);
    let mut dynamic = Vec::with_capacity(2);
    let mut pool = Vec::with_capacity(BASE_ORIGINS.len());
    let mut seen = HashSet::new();
    // A learned route keeps leading so observe_success survives route reordering.
    if let Some(origin) = preferred {
        if seen.insert(origin.clone()) {
            fixed.push(origin);
        }
    }
    // The canonical host leads site coverage whenever no learned route exists.
    let canonical = CANONICAL_ORIGIN.to_owned();
    if seen.insert(canonical.clone()) {
        fixed.push(canonical);
    }
    if seen.insert(current.clone()) {
        fixed.push(current.clone());
    }
    let random_origin = random_lanzou_origin(random_auto_suffix());
    if seen.insert(random_origin.clone()) {
        dynamic.push(random_origin);
    }
    if is_lanzouw_origin(&current) {
        let random_w = random_lanzou_origin('w');
        if seen.insert(random_w.clone()) {
            dynamic.push(random_w);
        }
    }
    for origin in BASE_ORIGINS {
        let origin = (*origin).to_owned();
        if seen.insert(origin.clone()) {
            pool.push(origin);
        }
    }
    rotate_candidate_origins(&mut pool);
    fixed.extend(dynamic);
    fixed.extend(pool);
    // Cooling sites move to the back (but stay in the list) so a fresh session can
    // recover from a learned-but-challenged route without dropping coverage.
    let mut ordered = Vec::with_capacity(fixed.len());
    let mut cooling = Vec::new();
    for origin in fixed {
        if site_is_challenged(&origin) {
            cooling.push(origin);
        } else {
            ordered.push(origin);
        }
    }
    ordered.extend(cooling);
    Ok(ordered)
}

pub(crate) fn candidates(value: &str, scope: NetworkScope) -> CoreResult<Vec<RouteCandidate>> {
    let canonical = source_key(value)?;
    let routed = route_url(value)?;
    let agents = preferred_agents(&canonical, scope);
    let origins = preferred_origins(&canonical, scope)?;
    let pairs = interleave_candidates(&origins, &agents);
    let mut output = Vec::with_capacity(pairs.len());
    let mut seen = HashSet::new();
    for (origin, agent) in pairs {
        if !seen.insert((origin.clone(), agent)) {
            continue;
        }
        output.push(RouteCandidate {
            url: route_on_origin(&routed, &origin)?,
            origin,
            agent,
        });
    }
    Ok(output)
}

pub(crate) fn observe_success(value: &str, scope: NetworkScope, route: &RouteCandidate) {
    let Ok(key) = source_key(value) else {
        return;
    };
    PROFILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .put(
            (key, scope),
            RoutePreference {
                origin: route.origin.clone(),
                agent: route.agent,
            },
        );
}

fn terminal_route_error(error: &CoreError) -> bool {
    // Some Lanzou mirrors/UA combinations answer with a cancellation shell for a
    // live share. Do not let one candidate suppress the rest of the adaptive
    // origin/UA route list; if all candidates are cancelled, the last error still
    // surfaces as share_cancelled.
    matches!(error.code, "password_required" | "cancelled")
}

/// Hard ceiling for ordinary route failures. The candidate list is the full
/// mirror x UA matrix, but retrying all of it is what escalates the WAF; eight
/// attempts is enough to cross site families without turning a failure into a
/// burst.
const MAX_ROUTE_ATTEMPTS: usize = 8;

pub(crate) fn race_candidates<T, F>(
    routes: Vec<RouteCandidate>,
    enforce_cooldown: bool,
    attempt: F,
) -> CoreResult<(RouteCandidate, T)>
where
    F: Fn(RouteCandidate) -> CoreResult<T>,
{
    let mut last_error = None;
    let mut first_share_cancelled = None;
    let mut first_cooling = None;
    let mut attempts = 0usize;
    for route in routes {
        // A challenged site stays untouched until the user verifies or the
        // cooldown expires; switching mirrors here is what re-triggers the WAF.
        // Only production enforces this; test policies keep every route usable.
        if enforce_cooldown && site_is_challenged(&route.origin) {
            first_cooling.get_or_insert(route);
            continue;
        }
        let mut result = None;
        // A reset TCP connection is not a routing verdict. Retry the same route
        // once so a transient transport failure never turns into a mirror hop.
        let mut retried_transport = false;
        while attempts < MAX_ROUTE_ATTEMPTS {
            attempts += 1;
            match attempt(route.clone()) {
                Err(error) if error.code == "network_error" && !retried_transport => {
                    retried_transport = true;
                }
                other => {
                    result = Some(other);
                    break;
                }
            }
        }
        let Some(result) = result else {
            break;
        };
        match result {
            Ok(value) => return Ok((route, value)),
            Err(error) if terminal_route_error(&error) => return Err(error),
            Err(error) if error.code == "verification_required" => {
                // Stop immediately: the page asked the user for a slider/verification.
                mark_challenged(&route.url);
                return Err(error);
            }
            Err(error) if error.code == "share_cancelled" => {
                if first_share_cancelled.is_none() {
                    first_share_cancelled = Some(error);
                }
            }
            Err(error) => last_error = Some(error),
        }
    }
    if attempts == 0 && enforce_cooldown {
        if let Some(route) = first_cooling {
            return Err(super::html::verification_required_error(&route.url));
        }
    }
    match (last_error, first_share_cancelled) {
        // A route-specific local validation failure loses to another route's verdict.
        (Some(error), Some(cancelled)) if error.code == "invalid_argument" => Err(cancelled),
        (Some(error), _) => Err(error),
        (None, Some(cancelled)) => Err(cancelled),
        (None, None) => Err(CoreError::remote("没有可用网络线路", true)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_cover_multiple_agents_and_origins_without_single_route_special_case() {
        let routes = candidates("https://www.lanzoux.com/test", NetworkScope::FileList).unwrap();
        let origins = routes
            .iter()
            .map(|route| route.origin.as_str())
            .collect::<HashSet<_>>();
        let agents = routes
            .iter()
            .map(|route| route.agent)
            .collect::<HashSet<_>>();
        assert!(origins.len() > 1);
        assert_eq!(agents.len(), UserAgentProfile::ALL.len());
        assert!(agents.iter().any(|profile| profile.is_desktop()));
        assert!(agents.iter().any(|profile| !profile.is_desktop()));
    }

    #[test]
    fn random_route_candidate_uses_five_letter_supported_subdomain() {
        let origins =
            preferred_origins("https://www.lanzoux.com/test", NetworkScope::FileList).unwrap();
        assert!(origins.iter().any(|origin| {
            Url::parse(origin)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .is_some_and(|host| {
                    RANDOM_AUTO_SUFFIXES.iter().any(|suffix| {
                        host.strip_suffix(&format!(".lanzou{suffix}.com"))
                            .is_some_and(|prefix| {
                                prefix.len() == 5
                                    && prefix.bytes().all(|byte| byte.is_ascii_lowercase())
                            })
                    })
                })
        }));
    }

    #[test]
    fn lanzouw_random_candidate_requires_explicit_lanzouw_input() {
        let random_lanzouw = |origin: &String| {
            Url::parse(origin)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .and_then(|host| host.strip_suffix(".lanzouw.com").map(str::to_owned))
                .is_some_and(|prefix| {
                    prefix.len() == 5 && prefix.bytes().all(|byte| byte.is_ascii_lowercase())
                })
        };
        // The native catalog ships www/wwc lanzouw mirrors, but the synthetic
        // five-letter lanzouw host is still only generated for explicit input.
        let automatic =
            preferred_origins("https://www.lanzoux.com/test", NetworkScope::FileList).unwrap();
        assert!(!automatic.iter().any(random_lanzouw));

        let explicit =
            preferred_origins("https://www.lanzouw.com/test", NetworkScope::FileList).unwrap();
        assert!(explicit.iter().any(random_lanzouw));
    }

    #[test]
    fn successful_route_and_profile_are_preferred_for_same_scope() {
        let value = "https://www.lanzoux.com/profile-test";
        let route = RouteCandidate {
            url: "https://www.lanzoux.com/profile-test".to_owned(),
            origin: "https://www.lanzoux.com".to_owned(),
            agent: UserAgentProfile::DesktopEdge,
        };
        observe_success(value, NetworkScope::ApiSearch, &route);
        let routes = candidates(value, NetworkScope::ApiSearch).unwrap();
        assert_eq!(
            routes.first().map(|route| route.origin.as_str()),
            Some(route.origin.as_str())
        );
        assert_eq!(
            preferred_agents(value, NetworkScope::ApiSearch).first(),
            Some(&route.agent)
        );
    }

    #[test]
    fn route_rewrite_preserves_share_path_and_virtual_folder_marker() {
        let routed = route_on_origin(
            "https://www.lanzoux.com/b1#lanzou-folder=42&title=tools",
            "https://www.lanzoux.com",
        )
        .unwrap();
        assert_eq!(
            routed,
            "https://www.lanzoux.com/b1#lanzou-folder=42&title=tools"
        );
    }

    #[test]
    fn single_share_cancelled_route_does_not_abort_fallback_candidates() {
        let routes = vec![
            RouteCandidate {
                url: "https://www.lanzoux.com/s/nanze".to_owned(),
                origin: "https://www.lanzoux.com".to_owned(),
                agent: UserAgentProfile::MobileChrome,
            },
            RouteCandidate {
                url: "https://wwc.lanzoux.com/s/nanze".to_owned(),
                origin: "https://wwc.lanzoux.com".to_owned(),
                agent: UserAgentProfile::DesktopChrome,
            },
        ];
        let (route, value) = race_candidates(routes, false, |route| {
            if route.origin == "https://www.lanzoux.com" {
                Err(CoreError::new("share_cancelled", "分享已取消", false))
            } else {
                Ok("parsed")
            }
        })
        .unwrap();
        assert_eq!(value, "parsed");
        assert_eq!(route.origin, "https://wwc.lanzoux.com");
    }

    #[test]
    fn verification_challenge_returns_from_the_challenging_route() {
        // lanzouy is an unused mirror in production data, so marking its cooldown
        // here cannot perturb the other route tests running in parallel.
        let routes = || {
            vec![
                RouteCandidate {
                    url: "https://www.lanzouy.com/s/challenge".to_owned(),
                    origin: "https://www.lanzouy.com".to_owned(),
                    agent: UserAgentProfile::MobileChrome,
                },
                RouteCandidate {
                    url: "https://wwc.lanzouy.com/s/challenge".to_owned(),
                    origin: "https://wwc.lanzouy.com".to_owned(),
                    agent: UserAgentProfile::DesktopChrome,
                },
            ]
        };
        let challenge_error = || {
            CoreError::new("verification_required", "需要完成滑动验证", false)
                .with_details(serde_json::json!({ "url": "https://www.lanzouy.com/s/challenge" }))
        };

        let challenge = race_candidates(routes(), false, |route: RouteCandidate| -> CoreResult<()> {
            if route.origin == "https://www.lanzouy.com" {
                Err(challenge_error())
            } else {
                Err(CoreError::remote("线路不可用", true))
            }
        })
        .expect_err("both routes must fail");
        assert_eq!(challenge.code, "verification_required");
        assert_eq!(
            challenge
                .details
                .as_ref()
                .and_then(|details| details.get("url"))
                .and_then(serde_json::Value::as_str),
            Some("https://www.lanzouy.com/s/challenge")
        );
    }

    #[test]
    fn verification_challenge_stops_after_the_first_attempt() {
        let routes = vec![
            RouteCandidate {
                url: "https://www.lanzouz.com/s/first".to_owned(),
                origin: "https://www.lanzouz.com".to_owned(),
                agent: UserAgentProfile::MobileChrome,
            },
            RouteCandidate {
                url: "https://wwc.lanzouz.com/s/second".to_owned(),
                origin: "https://wwc.lanzouz.com".to_owned(),
                agent: UserAgentProfile::DesktopChrome,
            },
        ];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result = race_candidates(routes, true, |_route: RouteCandidate| -> CoreResult<()> {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(super::super::html::verification_required_error(
                "https://www.lanzouz.com/s/first",
            ))
        });
        assert_eq!(result.unwrap_err().code, "verification_required");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ordinary_route_failures_stop_at_eight_attempts() {
        let routes = (0..40)
            .map(|index| RouteCandidate {
                url: format!("https://www.lanzouz.com/s/{index}"),
                origin: "https://www.lanzouz.com".to_owned(),
                agent: UserAgentProfile::MobileChrome,
            })
            .collect::<Vec<_>>();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let error = race_candidates(routes, false, |_route: RouteCandidate| -> CoreResult<()> {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(CoreError::remote("线路不可用", true))
        })
        .unwrap_err();
        assert_eq!(error.code, "remote_error");
        assert_eq!(calls.load(Ordering::SeqCst), MAX_ROUTE_ATTEMPTS);
    }

    #[test]
    fn cooling_candidates_skip_the_network_entirely() {
        let routes = vec![
            RouteCandidate {
                url: "https://www.lanzoua.com/s/one".to_owned(),
                origin: "https://www.lanzoua.com".to_owned(),
                agent: UserAgentProfile::MobileChrome,
            },
            RouteCandidate {
                url: "https://wwc.lanzoua.com/s/two".to_owned(),
                origin: "https://wwc.lanzoua.com".to_owned(),
                agent: UserAgentProfile::DesktopChrome,
            },
        ];
        for route in &routes {
            mark_challenged(&route.url);
        }
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let error = race_candidates(routes, true, |_route: RouteCandidate| -> CoreResult<()> {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(error.code, "verification_required");
        assert_eq!(
            error
                .details
                .as_ref()
                .and_then(|details| details.get("url"))
                .and_then(serde_json::Value::as_str),
            Some("https://www.lanzoua.com/s/one")
        );
        clear_challenged_host("www.lanzoua.com");
        clear_challenged_host("wwc.lanzoua.com");
    }

    #[test]
    fn challenged_sites_sort_behind_fresh_sites() {
        mark_challenged("https://www.lanzouq.com/s/challenge");
        let origins =
            preferred_origins("https://www.lanzouq.com/s/challenge", NetworkScope::FileList)
                .unwrap();
        let cooling = "https://www.lanzouq.com";
        let first_fresh = origins
            .iter()
            .position(|origin| origin != cooling)
            .expect("fresh origins must stay in the list");
        let cooling_position = origins
            .iter()
            .position(|origin| origin == cooling)
            .expect("cooling host must stay in the list");
        assert!(first_fresh < cooling_position);
        clear_challenged_host("www.lanzouq.com");
    }

    #[test]
    fn imported_verification_cookie_clears_the_site_cooldown() {
        let current = "https://www.lanzouw.com";
        let value = "https://www.lanzouw.com/s/verify";
        mark_challenged(value);
        let cooled = preferred_origins(value, NetworkScope::FileList).unwrap();
        let cooled_position = cooled
            .iter()
            .position(|origin| origin == current)
            .expect("current lanzouw route must stay listed");
        let fresh_position = cooled
            .iter()
            .position(|origin| origin_site(origin) != "lanzouw.com")
            .expect("fresh origins must stay in the list");
        assert!(
            cooled_position > fresh_position,
            "cooling site must sort behind fresh sites"
        );

        super::super::session::import_user_verification_cookie(
            value,
            "x5sec=cleared",
        )
        .unwrap();
        let restored = preferred_origins(value, NetworkScope::FileList).unwrap();
        let current_position = restored
            .iter()
            .position(|origin| origin == current)
            .expect("current lanzouw route must stay listed");
        assert!(
            current_position <= 1,
            "cleared site must lead again, got {current_position}"
        );
    }

    #[test]
    fn invalid_argument_route_still_yields_the_share_cancelled_verdict() {
        let routes = vec![
            RouteCandidate {
                url: "https://www.lanzoux.com/s/nanze".to_owned(),
                origin: "https://www.lanzoux.com".to_owned(),
                agent: UserAgentProfile::MobileChrome,
            },
            RouteCandidate {
                url: "https://wwc.lanzoux.com/s/nanze".to_owned(),
                origin: "https://wwc.lanzoux.com".to_owned(),
                agent: UserAgentProfile::DesktopChrome,
            },
        ];
        let error = race_candidates(routes, false, |route: RouteCandidate| -> CoreResult<()> {
            if route.origin == "https://www.lanzoux.com" {
                Err(CoreError::invalid("分享地址无效"))
            } else {
                Err(CoreError::new("share_cancelled", "分享已取消", false))
            }
        })
        .expect_err("both routes must fail");
        assert_eq!(error.code, "share_cancelled");
    }

    #[test]
    fn candidates_only_pair_origins_with_compatible_ua_families() {
        let routes =
            candidates("https://www.lanzoux.com/compat", NetworkScope::FileList).unwrap();
        assert!(routes
            .iter()
            .all(|route| origin_supports_agent(&route.origin, route.agent)));
        for route in &routes {
            match origin_site(&route.origin).as_str() {
                "lanzoum.com" => assert!(!route.agent.is_desktop()),
                "lanzouq.com" => assert!(matches!(
                    route.agent,
                    UserAgentProfile::MobileChrome | UserAgentProfile::MobileHuawei
                )),
                "lanzoui.com" | "lanzoup.com" => assert!(route.agent.is_desktop()),
                "lanzouo.com" => assert_ne!(route.agent, UserAgentProfile::MobileFirefox),
                _ => {}
            }
        }
        // The unrestricted sites still expose every family so coverage is not lost.
        let families = routes.iter().map(|route| route.agent).collect::<HashSet<_>>();
        assert_eq!(families.len(), UserAgentProfile::ALL.len());
    }

    #[test]
    fn first_round_covers_every_site_before_mirrors_repeat() {
        let origins = vec![
            "https://www.lanzoux.com".to_owned(),
            "https://wwc.lanzoux.com".to_owned(),
            "https://wwi.lanzoux.com".to_owned(),
            "https://www.lanzoui.com".to_owned(),
            "https://www.lanzoum.com".to_owned(),
        ];
        let pairs = interleave_candidates(&origins, &UserAgentProfile::ALL);
        let sites = origins.iter().map(|origin| origin_site(origin)).collect::<HashSet<_>>();
        assert_eq!(sites.len(), 3);
        let first_round_sites = pairs
            .iter()
            .take(sites.len())
            .map(|(origin, _)| origin_site(origin))
            .collect::<HashSet<_>>();
        assert_eq!(first_round_sites, sites);
        assert!(pairs
            .iter()
            .take(sites.len())
            .any(|(origin, _)| origin.ends_with("lanzoui.com")));
    }

    #[test]
    fn same_site_mirrors_do_not_exhaust_the_first_round_budget() {
        let origins = vec![
            "https://www.lanzoux.com".to_owned(),
            "https://wwc.lanzoux.com".to_owned(),
            "https://wwi.lanzoux.com".to_owned(),
            "https://wws.lanzoux.com".to_owned(),
            "https://www.lanzoui.com".to_owned(),
        ];
        let pairs = interleave_candidates(&origins, &UserAgentProfile::ALL);
        let lanzoui_index = pairs
            .iter()
            .position(|(origin, _)| origin.ends_with("lanzoui.com"))
            .expect("lanzoui must be scheduled");
        // Two sites: the cross-site round is two entries, so the four lanzoux
        // mirrors cannot push lanzoui past the first round.
        assert!(lanzoui_index < 2, "lanzoui scheduled at {lanzoui_index}");
    }

    #[test]
    fn canonical_origin_leads_first_batch_without_a_learned_route() {
        let routes =
            candidates("https://www.lanzoux.com/canonical-lead", NetworkScope::FileList).unwrap();
        assert_eq!(routes.first().map(|route| route.origin.as_str()), Some(CANONICAL_ORIGIN));
        assert!(origin_supports_agent(&routes[0].origin, routes[0].agent));
    }

    #[test]
    fn random_origins_stay_inside_the_compatible_agent_set() {
        for _ in 0..16 {
            let routes =
                candidates("https://www.lanzouw.com/random-bounds", NetworkScope::FileList).unwrap();
            assert!(routes
                .iter()
                .all(|route| origin_supports_agent(&route.origin, route.agent)));
        }
    }
}
