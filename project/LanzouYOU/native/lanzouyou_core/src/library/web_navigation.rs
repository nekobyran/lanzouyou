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
        if lower.starts_with("http:") {
            if let Ok(parsed) = reqwest::Url::parse(value) {
                if parsed.host_str().is_some_and(is_lanzou_web_host) {
                    // Plus 2.2.1: the WebView rejects cleartext requests, while Lanzou
                    // serves the same page over HTTPS. Upgrade only Lanzou hosts and
                    // keep every other scheme, host and path exactly as entered.
                    return json!({"url":format!("https://{}", &value["http://".len()..]), "kind":"url"});
                }
            }
        }
        return json!({"url":value, "kind":"url"});
    }
    if !value.contains(' ') && HOST.is_match(value) {
        return json!({"url":format!("https://{value}"), "kind":"url"});
    }
    let mut url = reqwest::Url::parse("https://www.bing.com/search").expect("valid search URL");
    url.query_pairs_mut().append_pair("q", value);
    json!({"url":url.as_str(), "kind":"search"})
}

/// Mirrors LanzouPlus `WebNavigationPolicy.LANZOU_HOST_PATTERN`: the
/// registrable label is a `lanzou*` or `lanzov` name below `.com`. This is
/// deliberately narrower than the request-host allowlist, which also contains
/// API and premium hosts that the in-app web navigation does not upgrade.
fn is_lanzou_web_host(host: &str) -> bool {
    let labels = host.to_ascii_lowercase().split('.').map(str::to_owned).collect::<Vec<_>>();
    let count = labels.len();
    if count < 2 || labels[count - 1] != "com" {
        return false;
    }
    let name = &labels[count - 2];
    name.starts_with("lanzou") || name == "lanzov"
}

#[cfg(test)]
mod tests {
    use super::resolve;
    use serde_json::json;

    #[test]
    fn plus_2_2_1_upgrades_only_lanzou_cleartext_navigation() {
        assert_eq!(
            resolve("http://www.lanzouw.com/b0abc?pwd=1"),
            json!({"url":"https://www.lanzouw.com/b0abc?pwd=1", "kind":"url"})
        );
        assert_eq!(
            resolve("HTTP://sub.lanzoux.com/ifile"),
            json!({"url":"https://sub.lanzoux.com/ifile", "kind":"url"})
        );
        assert_eq!(
            resolve("http://www.lanzov.com/abc"),
            json!({"url":"https://www.lanzov.com/abc", "kind":"url"})
        );
        for untouched in [
            "http://example.com/a",
            "http://ilanzou.com/a",
            "https://www.lanzouw.com/b0abc",
        ] {
            assert_eq!(
                resolve(untouched),
                json!({"url":untouched, "kind":"url"}),
                "{untouched}"
            );
        }
    }
}
