use super::{handle_registry, LibraryService};
use crate::model::Command;
use serde_json::json;

fn history_fixture() -> (tempfile::TempDir, LibraryService, String) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let service = LibraryService::new();
    let initialize: Command = serde_json::from_value(json!({
        "op":"library_workspace", "storageRoot":root,
        "request":{"action":"initialize", "preferences":{}, "sources":[
            {"sourceId":"same-id", "title":"Source", "shareUrl":"https://www.lanzoux.com/bparent"}
        ]}
    }))
    .unwrap();
    service.execute(initialize, None).unwrap();
    let url = "https://www.lanzoux.com/bparent#lanzou-folder=42";
    let reference = handle_registry::register_scoped(
        handle_registry::HandleTarget {
            source_id: "same-id".into(),
            title: "Child".into(),
            url: url.into(),
            share_url: url.into(),
            is_folder: true,
            single_software: false,
            password: String::new(),
        },
        handle_registry::ScopeParent {
            domain: handle_registry::ScopeDomain::Workspace,
            storage_root: root.into(),
            parent_id: "same-id".into(),
            parent_url: "https://www.lanzoux.com/bparent".into(),
        },
    )
    .unwrap();
    (directory, service, reference)
}

fn workspace_request(
    service: &LibraryService,
    root: &str,
    request: serde_json::Value,
) -> serde_json::Value {
    let command: Command = serde_json::from_value(
        json!({"op":"library_workspace", "storageRoot":root, "request":request}),
    )
    .unwrap();
    service.execute(command, None).unwrap()
}

#[test]
fn test_plus_scope_history_saved_records_omit_scope_ref() {
    let (directory, service, reference) = history_fixture();
    let root = directory.path().to_str().unwrap();
    let item = json!({"sourceId":"same-id", "title":"Child", "url":"https://www.lanzoux.com/bparent#lanzou-folder=42",
        "shareUrl":"https://www.lanzoux.com/bparent#lanzou-folder=42", "isFolder":true, "scopeRef":reference});
    workspace_request(
        &service,
        root,
        json!({"action":"favorite", "item":item, "selected":true}),
    );
    workspace_request(
        &service,
        root,
        json!({"action":"record_recent", "item":item}),
    );
    let path = directory
        .path()
        .join("data")
        .join("library")
        .join("workspace.json");
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for name in ["favorites", "recent"] {
        assert!(disk[name][0].get("scopeRef").is_none());
    }
    let reopened = workspace_request(&service, root, json!({"action":"snapshot"}));
    for name in ["favorites", "recent"] {
        let saved = &reopened[name][0]["item"];
        assert!(saved.get("scopeRef").is_none());
        assert_eq!(saved["title"], "Child");
        assert_eq!(saved["sourceId"], "same-id");
        assert_eq!(
            saved["url"],
            "https://www.lanzoux.com/bparent#lanzou-folder=42"
        );
    }
}

#[test]
fn test_plus_scope_history_existing_records_are_normalized_on_read() {
    let (directory, service, reference) = history_fixture();
    let root = directory.path().to_str().unwrap();
    let item = json!({"sourceId":"same-id", "title":"Child", "url":"https://www.lanzoux.com/bparent#lanzou-folder=42",
        "shareUrl":"https://www.lanzoux.com/bparent#lanzou-folder=42", "isFolder":true});
    workspace_request(
        &service,
        root,
        json!({"action":"favorite", "item":item, "selected":true}),
    );
    workspace_request(
        &service,
        root,
        json!({"action":"record_recent", "item":item}),
    );
    let path = directory
        .path()
        .join("data")
        .join("library")
        .join("workspace.json");
    let mut disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for name in ["favorites", "recent"] {
        disk[name][0]["scopeRef"] = json!(reference);
    }
    std::fs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
    let reopened = workspace_request(&service, root, json!({"action":"snapshot"}));
    for name in ["favorites", "recent"] {
        let saved = &reopened[name][0]["item"];
        assert!(saved.get("scopeRef").is_none());
        assert_eq!(saved["title"], "Child");
        assert_eq!(saved["sourceId"], "same-id");
        assert_eq!(
            saved["url"],
            "https://www.lanzoux.com/bparent#lanzou-folder=42"
        );
    }
    workspace_request(
        &service,
        root,
        json!({"action":"record_recent", "item":item}),
    );
    let normalized: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for name in ["favorites", "recent"] {
        assert!(normalized[name][0].get("scopeRef").is_none());
    }
}

#[test]
fn test_plus_scope_domain_catalog_target_and_search_reject_workspace_handle() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let mut registry = super::source_registry::SourceRegistry::open(directory.path()).unwrap();
    let imported = registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:domain-parent","kind":0,"title":"Parent","url":"https://www.lanzoux.com/bdomain-parent"}]}"#).unwrap();
    assert_eq!(imported.added, 1);
    let root_url = "https://www.lanzoux.com/bdomain-parent";
    let child_url = "https://www.lanzoux.com/bdomain-parent#lanzou-folder=42";
    let target = handle_registry::HandleTarget {
        source_id: "local:domain-parent".into(),
        title: "Child".into(),
        url: child_url.into(),
        share_url: child_url.into(),
        is_folder: true,
        single_software: false,
        password: String::new(),
    };
    let binding = |domain| handle_registry::ScopeParent {
        domain,
        storage_root: root.into(),
        parent_id: "local:domain-parent".into(),
        parent_url: root_url.into(),
    };
    let workspace = handle_registry::register_scoped(
        target.clone(),
        binding(handle_registry::ScopeDomain::Workspace),
    )
    .unwrap();
    let catalog = handle_registry::register_scoped(
        target.clone(),
        binding(handle_registry::ScopeDomain::Catalog),
    )
    .unwrap();
    let ordinary = handle_registry::register(target).unwrap();
    let item_ref = |handle: &str| super::CatalogItemRef {
        source_id: handle.into(),
        title: "Child".into(),
        url: child_url.into(),
        share_url: child_url.into(),
        folder_id: String::new(),
        is_folder: true,
    };

    assert!(registry
        .merged_catalog_target("", Some(&item_ref(&workspace)))
        .is_err());
    assert!(registry
        .merged_search_plan_for_kind(
            "needle",
            std::slice::from_ref(&workspace),
            &[],
            0,
            crate::library::model::SourceKind::All
        )
        .is_err());
    for handle in [&catalog, &ordinary] {
        assert!(registry
            .merged_catalog_target("", Some(&item_ref(handle)))
            .is_ok());
        let plan = registry
            .merged_search_plan_for_kind(
                "needle",
                std::slice::from_ref(handle),
                &[],
                0,
                crate::library::model::SourceKind::All,
            )
            .unwrap();
        assert_eq!(plan.sources.len(), 1);
        assert_eq!(plan.sources[0].share_url, child_url);
    }
}

#[test]
fn test_workspace_browse_folder_items_keep_source_and_receive_bound_scope_ref() {
    let source = super::LibrarySource {
        source_id: "same-id".into(),
        title: "Source".into(),
        share_url: "https://www.lanzoux.com/bparent".into(),
        password: "current-code".into(),
    };
    let parent = handle_registry::ScopeParent {
        domain: handle_registry::ScopeDomain::Workspace,
        storage_root: r"D:\fixture\workspace".into(),
        parent_id: source.source_id.clone(),
        parent_url: source.share_url.clone(),
    };
    let mut folder = super::LibraryFolder {
        items: vec![
            super::LibraryItem {
                source_id: source.source_id.clone(),
                title: "Child".into(),
                url: "https://www.lanzoux.com/bparent#lanzou-folder=42".into(),
                is_folder: true,
                ..Default::default()
            },
            super::LibraryItem {
                source_id: source.source_id.clone(),
                title: "File".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    super::bind_workspace_folder_items(&mut folder, &source, &parent).unwrap();
    let json = serde_json::to_value(&folder).unwrap();
    assert_eq!(json["items"][0]["sourceId"], "same-id");
    let reference = json["items"][0]["scopeRef"].as_str().unwrap();
    let (target, bound) = handle_registry::resolve_scoped(reference).unwrap();
    assert_eq!(bound, Some(parent));
    assert_eq!(target.source_id, "same-id");
    assert_eq!(target.password, "current-code");
    assert!(json["items"][1].get("scopeRef").is_none());
}

#[test]
fn test_workspace_browse_rejects_cross_domain_scope_before_network() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let service = LibraryService::new();
    let initialize: Command = serde_json::from_value(json!({
        "op":"library_workspace", "storageRoot":root,
        "request":{"action":"initialize", "preferences":{}, "sources":[
            {"sourceId":"same-id", "title":"Source", "shareUrl":"https://www.lanzoux.com/bparent"}
        ]}
    }))
    .unwrap();
    service.execute(initialize, None).unwrap();
    let child = "https://www.lanzoux.com/bparent#lanzou-folder=42";
    let handle = handle_registry::register_scoped(
        handle_registry::HandleTarget {
            source_id: "same-id".into(),
            title: "Child".into(),
            url: child.into(),
            share_url: child.into(),
            is_folder: true,
            single_software: false,
            password: String::new(),
        },
        handle_registry::ScopeParent {
            domain: handle_registry::ScopeDomain::Catalog,
            storage_root: root.into(),
            parent_id: "same-id".into(),
            parent_url: "https://www.lanzoux.com/bparent".into(),
        },
    )
    .unwrap();
    let command: Command = serde_json::from_value(json!({
        "op":"library_workspace_call", "storageRoot":root,
        "command":{"op":"library_browse", "sourceId":"same-id", "shareUrl":child, "scopeRef":handle}
    }))
    .unwrap();
    assert!(service.execute(command, None).is_err());
}
