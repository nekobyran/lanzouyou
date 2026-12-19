use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};

static EXPLAINED_SHARE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^(https?://(?:[a-z0-9-]+\.)?(?:lanzou[a-z]*|lanzo)\.com/(?:[ib][a-z0-9_-]+|[su]/[a-z0-9_-]+))([\p{Han}，。；、])")
        .expect("valid share input pattern")
});
static HOST: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^(?:localhost|(?:[a-z0-9-]+\.)+[a-z]{2,})(?:[:/].*)?$")
        .expect("valid browser host pattern")
});

pub(super) fn resolve(input: &str) -> Value {
    let trimmed = input.trim_matches(|c: char| c <= ' ');
    let value = EXPLAINED_SHARE
        .captures(trimmed)
        .and_then(|captures| captures.get(1))
        .map_or(trimmed, |matched| matched.as_str());
    let lower = value.to_ascii_lowercase();
    if value.is_empty() {
        return json!({"url":"https://www.bing.com/", "kind":"url"});
    }
    if lower.starts_with("http:") || lower.starts_with("https:") {
        return json!({"url":value, "kind":"url"});
    }
    if !value.contains(' ') && HOST.is_match(value) {
        return json!({"url":format!("https://{value}"), "kind":"url"});
    }
    let mut url = reqwest::Url::parse("https://www.bing.com/search").expect("valid search URL");
    url.query_pairs_mut().append_pair("q", value);
    json!({"url":url.as_str(), "kind":"search"})
}
