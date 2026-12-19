//! Contract tests for explicit source-link sharing, using local registry fixtures.
use super::{rate_limit::RateLimiter, resolve::DirectExchangeDelays, url, LibraryService};
use crate::model::Command;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

fn source_share(
    service: &LibraryService,
    root: &str,
    ids: &[&str],
) -> crate::error::CoreResult<Value> {
    let command: Command = serde_json::from_value(json!({
        "op":"catalog_source_share", "storageRoot":root, "nodeIds":ids,
    }))
    .expect("catalog_source_share must be a supported core command");
    service.execute(command, None)
}

fn fixture(root: &str) {
    super::source_registry::with_registry(root, |registry| {
        let imported = registry.import_rules_bytes(0, br#"{"version":2,"sources":[
          {"v":2,"id":"local:plain","kind":0,"title":"Plain","url":"https://www.lanzoux.com/bplain","password":"fixture-code"},
          {"v":2,"id":"local:web","kind":3,"title":"Website","url":"https://example.com/tools"},
          {"v":2,"id":"https://github.com/example/lzpmarket-fixture","kind":4,"title":"Repository","url":"https://github.com/example/lzpmarket-fixture"},
          {"v":2,"id":"local:collection","kind":1,"title":"Collection","members":[
            {"id":"folder","kind":3,"title":"Folder"},
            {"id":"one","parent":"folder","kind":1,"title":"One","url":"https://www.lanzoux.com/ione","password":"item-code"},
            {"id":"two","parent":"folder","kind":2,"title":"Two","url":"https://www.lanzoux.com/btwo"},
            {"id":"same","kind":1,"title":"Same","url":"https://www.lanzoux.com/ione","password":"item-code"}
          ]}
        ]}"#)?;
        assert_eq!(imported.added, 4, "test source fixture must be valid");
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
fn test_plus_catalog_source_share_flattens_local_members_and_preserves_typed_links() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    fixture(root);
    let response = source_share(
        &service(),
        root,
        &[
            "local:plain",
            "local:web",
            "https://github.com/example/lzpmarket-fixture",
            "local:collection",
            "local:plain",
        ],
    )
    .unwrap();
    assert_eq!(
        response["lines"],
        json!([
            "https://www.lanzoux.com/bplain fixture-code",
            "https://example.com/tools",
            "https://github.com/example/lzpmarket-fixture",
            "https://www.lanzoux.com/ione item-code",
            "https://www.lanzoux.com/btwo"
        ])
    );
    let snapshot =
        super::source_registry::with_registry(root, |registry| Ok(registry.snapshot())).unwrap();
    let public = serde_json::to_string(&snapshot).unwrap();
    assert!(!public.contains("fixture-code"));
    assert!(!public.contains("item-code"));
}

#[test]
fn test_plus_catalog_source_share_rejects_unknown_node_without_partial_success() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    fixture(root);
    let result = source_share(&service(), root, &["local:plain", "missing:node"]);
    assert!(result.is_err());
}
