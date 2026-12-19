use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use flate2::{write::GzEncoder, Compression};

use super::*;
use crate::library::{
    model::{LibrarySearchOptions, LibrarySource, MODE_MASK_INDEX},
    rate_limit::RateLimiter,
    url::SecurityPolicy,
};

fn workspace() -> (tempfile::TempDir, String) {
    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = directory.path().to_string_lossy().to_string();
    (directory, root)
}

fn fixture_path(root: &str, name: &str, body: &str) -> PathBuf {
    let path = Path::new(root).join(name);
    fs::write(&path, body).expect("fixture write");
    path
}

const FIXTURE: &str = r#"{
  "title": "Fixture Library",
  "builtAt": 1700000000000,
  "sourceCount": 2,
  "coverage": [
    {"sourceId": "s1", "entryCount": 1},
    {"sourceId": "s2", "entryCount": 0}
  ],
  "entries": [
    {
      "title": "Alpha Toolkit",
      "url": "https://www.lanzouw.com/a1",
      "share": "https://www.lanzouw.com/a1",
      "source": "Tools",
      "sourceId": "s1",
      "password": "secret-code"
    },
    {
      "title": "Beta Utility",
      "url": "https://www.lanzouw.com/a2",
      "source": "Tools",
      "sourceId": "s1"
    },
    {
      "title": "Gamma From Other Source",
      "url": "https://www.lanzouw.com/a3",
      "source": "Elsewhere",
      "sourceId": "s9"
    }
  ]
}"#;

fn import_fixture(root: &str) -> Value {
    let path = fixture_path(root, "fixture.json", FIXTURE);
    super::import(root, &path.to_string_lossy(), "", "").expect("import fixture")
}

fn source() -> LibrarySource {
    LibrarySource {
        source_id: "s1".to_owned(),
        title: "Tools".to_owned(),
        share_url: "https://www.lanzouw.com/b1".to_owned(),
        password: String::new(),
    }
}

#[test]
fn test_static_index_import_list_select_and_delete_persist() {
    let (_directory, root) = workspace();
    let imported = import_fixture(&root);
    let info = &imported["imported"];
    assert_eq!(info["name"], "Fixture Library");
    assert_eq!(info["builtAt"], 1_700_000_000_000_u64);
    assert_eq!(info["entryCount"], 3);
    assert_eq!(info["sourceCount"], 2);
    assert_eq!(info["coveredSourceCount"], 1);
    assert_eq!(info["sizeBytes"].as_u64().unwrap() > 0, true);
    assert_eq!(info["rawBytes"].as_u64().unwrap() > 0, true);
    let id = info["id"].as_str().expect("id").to_owned();
    assert!(id.starts_with("si-"));

    let listed = super::list(&root).expect("list");
    assert_eq!(listed["enabled"], false);
    assert_eq!(listed["selectedId"], "");
    assert_eq!(listed["indexes"].as_array().unwrap().len(), 1);

    let selected = super::select(&root, &id).expect("select");
    assert_eq!(selected["selectedId"], id);

    let enabled = super::set_enabled(&root, true).expect("enable");
    assert_eq!(enabled["enabled"], true);

    // A fresh call reads both decisions back from disk.
    let persisted = super::list(&root).expect("list again");
    assert_eq!(persisted["enabled"], true);
    assert_eq!(persisted["selectedId"], id);

    let deleted = super::delete(&root, &id).expect("delete");
    assert!(deleted["indexes"].as_array().unwrap().is_empty());
    assert_eq!(deleted["selectedId"], "");
    assert!(!Layout::open(&root).unwrap().index_path(&id).is_file());
}

#[test]
fn test_static_index_import_accepts_gzip_bytes_without_credentials() {
    let (_directory, root) = workspace();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(FIXTURE.as_bytes()).unwrap();
    let gzip = encoder.finish().unwrap();
    assert!(super::is_gzip(&gzip));
    let encoded = STANDARD.encode(&gzip);
    let imported = super::import(&root, "", &encoded, "gzip-index.gz").expect("import");
    assert_eq!(imported["imported"]["entryCount"], 3);
    assert_eq!(imported["imported"]["name"], "Fixture Library");

    let layout = Layout::open(&root).unwrap();
    let registry = load_registry(&layout).unwrap();
    let stored = fs::read(layout.index_path(&registry.indexes[0].id)).unwrap();
    let text = String::from_utf8(stored).unwrap();
    assert!(!text.contains("secret-code"), "credentials must not persist");
    assert!(!text.contains("password"));
}

#[test]
fn test_static_index_rejects_empty_malformed_and_oversized_files() {
    let (_directory, root) = workspace();
    let empty = STANDARD.encode(b"[]");
    let error = super::import(&root, "", &empty, "").unwrap_err();
    assert!(error.message.contains("条目为空"), "{}", error.message);

    let malformed = STANDARD.encode(b"{not-json");
    let error = super::import(&root, "", &malformed, "").unwrap_err();
    assert!(error.message.contains("JSON"), "{}", error.message);

    let missing = fixture_path(&root, "missing.json", r#"{"title":"x"}"#);
    let error = super::import(&root, &missing.to_string_lossy(), "", "").unwrap_err();
    assert!(error.message.contains("entries"), "{}", error.message);

    let huge = Path::new(&root).join("huge.json");
    let file = fs::File::create(&huge).unwrap();
    file.set_len(MAX_IMPORT_BYTES + 1).unwrap();
    drop(file);
    let error = super::import(&root, &huge.to_string_lossy(), "", "").unwrap_err();
    assert!(error.message.contains("过大"), "{}", error.message);
}

#[test]
fn test_static_index_search_only_uses_enabled_selected_index() {
    let (_directory, root) = workspace();
    let imported = import_fixture(&root);
    let id = imported["imported"]["id"].as_str().unwrap().to_owned();
    let policy = SecurityPolicy::Production;
    let sources = vec![source()];

    // Disabled: nothing participates even when selected.
    super::select(&root, &id).unwrap();
    assert!(super::search_selected(&root, "alpha", 0, &sources, &policy).is_empty());

    super::set_enabled(&root, true).unwrap();
    let hits = super::search_selected(&root, "alpha", 0, &sources, &policy);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Alpha Toolkit");
    assert_eq!(hits[0].source_id, "s1");
    assert!(hits[0].indexed);

    // Rows from sources outside the request are never injected.
    let other = super::search_selected(&root, "gamma", 0, &sources, &policy);
    assert!(other.is_empty());

    // Only the selected index answers, even when another one is registered.
    let other_path = fixture_path(
        &root,
        "other.json",
        r#"[{"title":"Alpha Other","url":"https://www.lanzouw.com/o1","source":"Tools","sourceId":"s1"}]"#,
    );
    let other_import = super::import(&root, &other_path.to_string_lossy(), "", "").unwrap();
    let other_id = other_import["imported"]["id"].as_str().unwrap().to_owned();
    let hits = super::search_selected(&root, "alpha", 0, &sources, &policy);
    assert_eq!(hits[0].title, "Alpha Toolkit");

    super::select(&root, &other_id).unwrap();
    let hits = super::search_selected(&root, "alpha", 0, &sources, &policy);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Alpha Other");

    // Unknown selection is rejected instead of silently clearing.
    let error = super::select(&root, "missing").unwrap_err();
    assert_eq!(error.code, "static_index_not_found");
}

#[test]
fn test_static_index_search_dedupes_and_keeps_stable_order() {
    let (_directory, root) = workspace();
    let path = fixture_path(
        &root,
        "dup.json",
        r#"[
          {"title":"Alpha One","url":"https://www.lanzouw.com/same","sourceId":"s1"},
          {"title":"Alpha Two","url":"https://www.lanzouw.com/same","sourceId":"s1"},
          {"title":"Alpha Three","url":"https://www.lanzouw.com/three","sourceId":"s1"},
          {"title":"Alpha Four","url":"https://www.lanzouw.com/four","sourceId":"s1"}
        ]"#,
    );
    let imported = super::import(&root, &path.to_string_lossy(), "", "").unwrap();
    let id = imported["imported"]["id"].as_str().unwrap().to_owned();
    super::select(&root, &id).unwrap();
    super::set_enabled(&root, true).unwrap();
    let hits = super::search_selected(
        &root,
        "alpha",
        0,
        &[source()],
        &SecurityPolicy::Production,
    );
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].title, "Alpha One");
    assert_eq!(hits[1].title, "Alpha Three");
    assert_eq!(hits[2].title, "Alpha Four");
}

#[test]
fn test_static_index_entries_merge_into_search_results() {
    let (_directory, root) = workspace();
    let imported = import_fixture(&root);
    let id = imported["imported"]["id"].as_str().unwrap().to_owned();
    super::select(&root, &id).unwrap();
    super::set_enabled(&root, true).unwrap();

    let options = LibrarySearchOptions {
        mode_mask: MODE_MASK_INDEX,
        index_storage_root: root.clone(),
        ..LibrarySearchOptions::default()
    };
    let result = crate::library::search::search(
        "alpha".to_owned(),
        vec![source()],
        options,
        SecurityPolicy::Production,
        Arc::new(RateLimiter::production()),
        None,
    )
    .expect("search");
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].title, "Alpha Toolkit");
    assert!(result.items[0].indexed);
}

#[test]
fn test_static_index_commands_dispatch_through_core_ffi_schema() {
    let (_directory, root) = workspace();
    let path = fixture_path(&root, "dispatch.json", FIXTURE);
    let path = path.to_string_lossy().replace('\\', "/");
    let request = format!(
        r#"{{"op":"static_index_import","storageRoot":"{}","path":"{}"}}"#,
        root.replace('\\', "/"),
        path
    );
    let value: Value = serde_json::from_str(&crate::dispatch::dispatch_json(&request)).unwrap();
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["data"]["imported"]["entryCount"], 3);
    let id = value["data"]["imported"]["id"].as_str().unwrap().to_owned();

    for request in [
        format!(
            r#"{{"op":"static_index_select","storageRoot":"{}","id":"{}"}}"#,
            root.replace('\\', "/"),
            id
        ),
        format!(
            r#"{{"op":"static_index_set_enabled","storageRoot":"{}","enabled":true}}"#,
            root.replace('\\', "/")
        ),
        format!(
            r#"{{"op":"static_index_list","storageRoot":"{}"}}"#,
            root.replace('\\', "/")
        ),
        format!(
            r#"{{"op":"static_index_delete","storageRoot":"{}","id":"{}"}}"#,
            root.replace('\\', "/"),
            id
        ),
    ] {
        let value: Value = serde_json::from_str(&crate::dispatch::dispatch_json(&request)).unwrap();
        assert_eq!(value["ok"], true, "{request} -> {value}");
    }
}
