use super::{source_registry::SourceRegistry, LibraryService};
use crate::model::Command;
use serde_json::{json, Value};

fn dispatch(service: &LibraryService, value: Value) -> Value {
    let command: Command = serde_json::from_value(value).unwrap();
    service.execute(command, None).unwrap()
}

#[test]
fn test_plus_home_kind_workspace_filters_scoped_sources_without_network() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let service = LibraryService::new();
    dispatch(
        &service,
        json!({
            "op":"library_workspace", "storageRoot":root,
            "request":{"action":"initialize", "preferences":{}, "sources":[
                {"sourceId":"tool", "title":"Needle tool", "shareUrl":"https://www.lanzoux.com/btool", "category":"Tools"},
                {"sourceId":"other", "title":"Needle other", "shareUrl":"https://www.lanzoux.com/bother", "category":"Books"}
            ]}
        }),
    );
    let query = |kind: &str| {
        dispatch(
            &service,
            json!({
                "op":"library_workspace", "storageRoot":root,
                "request":{"action":"search_sources", "query":"needle", "sourceIds":["tool"],
                    "categories":["Tools"], "sourceKind":kind}
            }),
        )
    };
    assert_eq!(query("lanzou")["sourceIds"], json!(["tool"]));
    assert_eq!(query("all")["sourceIds"], json!(["tool"]));
    assert_eq!(query("website")["sourceIds"], json!([]));
    let omitted = dispatch(
        &service,
        json!({
            "op":"library_workspace", "storageRoot":root,
            "request":{"action":"search_sources", "query":"needle", "sourceIds":["tool"], "categories":["Tools"]}
        }),
    );
    assert_eq!(omitted["sourceIds"], json!(["tool"]));
}

#[test]
fn test_plus_home_kind_catalog_intersects_paths_categories_and_source_kind() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let mut registry = SourceRegistry::open(directory.path()).unwrap();
    let imported = registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:home-lanzou","kind":2,"title":"Needle cloud","url":"https://www.lanzoux.com/icloud"},{"v":2,"id":"local:home-web","kind":3,"title":"Needle web","url":"https://example.com/plus-kind-web"},{"v":2,"id":"local:home-outside","kind":3,"title":"Needle outside","url":"https://example.org/plus-kind-outside"}]}"#).unwrap();
    assert_eq!(imported.added, 3);
    assert_eq!(imported.invalid, 0);
    let snapshot = registry.snapshot();
    let id = |title: &str| {
        snapshot
            .user_sources
            .iter()
            .find(|source| source.title == title)
            .unwrap()
            .id
            .clone()
    };
    let cloud_id = id("Needle cloud");
    let web_id = id("Needle web");
    let outside_id = id("Needle outside");
    registry
        .set_node_categories(1, &cloud_id, vec!["Tools".into()])
        .unwrap();
    registry
        .set_node_categories(2, &web_id, vec!["Media".into()])
        .unwrap();
    registry
        .set_node_categories(3, &outside_id, vec!["Tools".into()])
        .unwrap();
    drop(registry);
    let service = LibraryService::new();
    let query = |kind: &str| {
        let result = dispatch(
            &service,
            json!({
                "op":"catalog_search", "storageRoot":root, "query":"needle",
                "scopeIds":[cloud_id, web_id],
                "categoryIds":["Tools", "Media"], "options":{"sourceKind":kind}
            }),
        );
        result["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["title"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(query("lanzou"), vec!["Needle cloud"]);
    assert_eq!(query("website"), vec!["Needle web"]);
    let all = query("all");
    assert_eq!(all.len(), 2);
    assert!(all.contains(&"Needle cloud".to_owned()));
    assert!(all.contains(&"Needle web".to_owned()));
    let omitted = dispatch(
        &service,
        json!({
            "op":"catalog_search", "storageRoot":root, "query":"needle",
            "scopeIds":[cloud_id, web_id],
            "categoryIds":["Tools", "Media"], "options":{}
        }),
    );
    assert_eq!(omitted["items"].as_array().unwrap().len(), 2);
}
