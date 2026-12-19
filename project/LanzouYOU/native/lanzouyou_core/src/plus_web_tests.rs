// These tests deliberately use the existing JSON parser ABI, not new Rust types.
use crate::parser_dispatch_json;
use serde_json::{json, Value};

fn dispatch(request: Value) -> Value {
    serde_json::from_str(&parser_dispatch_json(&request.to_string())).unwrap()
}

#[test]
fn test_plus_web_input_matches_official_navigation_policy() {
    let cases = [
        ("", "https://www.bing.com/", "url"),
        (
            "  https://example.com/path?q=1  ",
            "https://example.com/path?q=1",
            "url",
        ),
        ("http://example.com/a", "http://example.com/a", "url"),
        ("example.com/path", "https://example.com/path", "url"),
        (
            "蓝奏 云",
            "https://www.bing.com/search?q=%E8%93%9D%E5%A5%8F+%E4%BA%91",
            "search",
        ),
        (
            "a+b & c",
            "https://www.bing.com/search?q=a%2Bb+%26+c",
            "search",
        ),
        (
            "https://www.lanzouw.com/ifile蓝奏云分享",
            "https://www.lanzouw.com/ifile",
            "url",
        ),
    ];
    for (input, url, kind) in cases {
        let response = dispatch(json!({"op":"web_input_resolve", "input":input}));
        assert_eq!(response["ok"], true, "input: {input}");
        assert_eq!(response["data"]["url"], url, "input: {input}");
        assert_eq!(response["data"]["kind"], kind, "input: {input}");
    }
}

#[test]
fn test_plus_web_home_default_persists_without_changing_search_options() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let initialized = dispatch(json!({
        "op":"library_workspace", "storageRoot":root,
        "request":{"action":"initialize", "sources":[], "preferences":{
            "searchScope":"currentSource", "search":{"modeMask":2}
        }}
    }));
    assert_eq!(initialized["ok"], true);
    let mut preferences = initialized["data"]["preferences"].clone();
    assert_eq!(preferences["homeSearchDefault"], "lanzou");
    assert_eq!(preferences["searchScope"], "currentSource");
    assert_eq!(preferences["search"]["modeMask"], 2);
    for expected in ["lanzou", "all", "website", "web"] {
        preferences["homeSearchDefault"] = json!(expected);
        let saved = dispatch(json!({
            "op":"library_workspace", "storageRoot":root,
            "request":{"action":"save_preferences", "preferences":preferences}
        }));
        assert_eq!(saved["ok"], true, "default: {expected}");
        let restored = dispatch(json!({
            "op":"library_workspace", "storageRoot":root,
            "request":{"action":"snapshot"}
        }));
        assert_eq!(restored["ok"], true, "default: {expected}");
        let restored_preferences = &restored["data"]["preferences"];
        assert_eq!(restored_preferences["homeSearchDefault"], expected);
        assert_eq!(restored_preferences["searchScope"], "currentSource");
        assert_eq!(restored_preferences["search"]["modeMask"], 2);
    }
}
