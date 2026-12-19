//! JSON contract tests for selected-source v2 export.
use super::{rate_limit::RateLimiter, resolve::DirectExchangeDelays, url, LibraryService};
use crate::model::Command;
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Arc, time::Duration};

const REPO: &str = "https://github.com/example/lzpmarket-fixture";

fn export(
    service: &LibraryService,
    root: &str,
    destination: &Path,
    workspace: &[&str],
    catalog: &[&str],
    mode: Option<&str>,
) -> crate::error::CoreResult<Value> {
    let command: Command = serde_json::from_value(json!({
        "op":"source_selection_export", "storageRoot":root, "destinationPath":destination.to_str().unwrap(),
        "workspaceSourceIds":workspace, "catalogNodeIds":catalog, "repositoryMode":mode,
    })).expect("source_selection_export must be a supported core command");
    service.execute(command, None)
}

fn fixture(root: &str) {
    let workspace: super::WorkspaceRequest = serde_json::from_value(json!({
        "action":"initialize", "sources":[
            {"sourceId":"chosen", "title":"Chosen workspace", "shareUrl":"https://www.lanzoux.com/bchosen", "accessCode":"workspace-code"},
            {"sourceId":"excluded", "title":"Excluded", "shareUrl":"https://www.lanzoux.com/bexcluded"}
        ], "preferences":super::workspace::WorkspacePreferences::default()
    })).unwrap();
    super::workspace::execute(root, workspace).unwrap();
    super::source_registry::with_registry(root, |registry| {
        let imported = registry.import_rules_bytes(0, br#"{"version":2,"sources":[
          {"v":2,"id":"local:chosen","kind":0,"title":"Chosen catalog","url":"https://www.lanzoux.com/bcatalog","password":"catalog-code"},
          {"v":2,"id":"local:unselected","kind":0,"title":"Unselected","url":"https://www.lanzoux.com/bunselected"},
          {"v":2,"id":"https://github.com/example/lzpmarket-fixture","kind":4,"title":"Repo","url":"https://github.com/example/lzpmarket-fixture"},
          {"v":2,"id":"local:group","kind":1,"title":"Group","members":[{"id":"member","kind":1,"title":"Member","url":"https://www.lanzoux.com/imember","password":"member-code"}]}
        ]}"#)?;
        assert_eq!(imported.added, 4);
        Ok(())
    }).unwrap();
}

fn service() -> LibraryService {
    LibraryService {
        policy: url::SecurityPolicy::Test {
            origin: "http://127.0.0.1:1".into(),
        },
        limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
        exchange_delays: DirectExchangeDelays::ZERO,
    }
}

#[test]
fn test_plus_source_selection_export_mixed_subset_roundtrips_as_v2() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    fixture(root);
    let output = dir.path().join("selected.json");
    let reply = export(
        &service(),
        root,
        &output,
        &["chosen"],
        &["local:chosen", "local:group"],
        None,
    )
    .unwrap();
    let reply_text = reply.to_string();
    assert!(
        !reply_text.contains("workspace-code")
            && !reply_text.contains("catalog-code")
            && !reply_text.contains("member-code")
    );
    let bytes = fs::read(&output).unwrap();
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(document["version"], 2);
    let raw = String::from_utf8(bytes.clone()).unwrap();
    assert!(
        raw.contains("workspace-code")
            && raw.contains("catalog-code")
            && raw.contains("member-code")
    );
    assert!(!raw.contains("bexcluded") && !raw.contains("bunselected"));
    let imported_root = tempfile::tempdir().unwrap();
    let imported =
        super::source_registry::with_registry(imported_root.path().to_str().unwrap(), |registry| {
            registry.import_rules_bytes(0, &bytes)
        })
        .unwrap();
    assert_eq!(imported.added, 3);
    assert_eq!(imported.invalid, 0);
}

#[test]
fn test_plus_source_selection_export_repository_choice_and_static_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    fixture(root);
    crate::lzpmarket::install_seed_repository(root, REPO,
        &json!({"schema":1,"name":"lzpmarket-fixture","version":"1.0.0","versionMode":"semantic"}),
        &json!({"version":2,"sources":[{"v":2,"id":"repo:one","kind":0,"title":"Cached","url":"https://www.lanzoux.com/bcached"}]})).unwrap();
    let missing_choice = dir.path().join("choice.json");
    let error = export(&service(), root, &missing_choice, &[], &[REPO], None).unwrap_err();
    assert_eq!(error.code, "export_choice_required");
    assert!(!missing_choice.exists());
    let linked = dir.path().join("linked.json");
    export(&service(), root, &linked, &[], &[REPO], Some("github_link")).unwrap();
    let linked: Value = serde_json::from_slice(&fs::read(linked).unwrap()).unwrap();
    assert_eq!(linked["sources"][0]["kind"], 4);
    assert_eq!(linked["sources"][0]["url"], REPO);
    let static_path = dir.path().join("static.json");
    export(&service(), root, &static_path, &[], &[REPO], Some("static")).unwrap();
    let static_rules: Value = serde_json::from_slice(&fs::read(static_path).unwrap()).unwrap();
    assert_eq!(
        static_rules["sources"][0]["url"],
        "https://www.lanzoux.com/bcached"
    );
    assert_eq!(static_rules["sources"][0]["kind"], 0);
}

#[test]
fn test_plus_source_selection_export_empty_or_unknown_selection_does_not_touch_destination() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    fixture(root);
    let output = dir.path().join("existing.json");
    fs::write(&output, b"existing").unwrap();
    assert!(export(&service(), root, &output, &[], &[], None).is_err());
    assert!(export(
        &service(),
        root,
        &output,
        &["chosen"],
        &["missing:node"],
        None
    )
    .is_err());
    assert_eq!(fs::read(output).unwrap(), b"existing");
}
