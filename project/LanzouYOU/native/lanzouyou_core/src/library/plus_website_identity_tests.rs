use super::source_registry::{export_seed, initialize_seed, SourceRegistry};

const RULES: &[u8] = br#"{"version":2,"sources":[
  {"v":2,"id":"local:web-one","kind":3,"title":"Web One","url":"https://example.com/"},
  {"v":2,"id":"local:web-two","kind":3,"title":"Web Two","url":"https://example.org/"},
  {"v":2,"id":"local:web-duplicate","kind":3,"title":"Web One Again","url":"https://example.com/"},
  {"v":2,"id":"local:cloud-one","kind":2,"title":"Cloud One","url":"https://www.lanzoux.com/iidentitycase20261104"},
  {"v":2,"id":"local:cloud-mirror","kind":2,"title":"Cloud Mirror","url":"https://www.lanzouw.com/iidentitycase20261104"}
]}"#;

#[test]
fn test_plus_website_identity_import_and_repeat_preserve_distinct_hosts() {
    let directory = tempfile::tempdir().unwrap();
    let mut registry = SourceRegistry::open(directory.path()).unwrap();
    let first = registry.import_rules_bytes(0, RULES).unwrap();
    assert_eq!((first.added, first.duplicates, first.invalid), (3, 2, 0));
    let snapshot = registry.snapshot();
    assert_eq!(snapshot.user_sources.len(), 3);
    let urls: Vec<_> = snapshot
        .user_sources
        .iter()
        .map(|source| source.share_url.as_str())
        .collect();
    assert!(urls.contains(&"https://example.com/"));
    assert!(urls.contains(&"https://example.org/"));
    let repeated = registry
        .import_rules_bytes(first.generation, RULES)
        .unwrap();
    assert_eq!(
        (repeated.added, repeated.duplicates, repeated.invalid),
        (0, 5, 0)
    );
}

#[test]
fn test_plus_website_identity_seed_roundtrip_preserves_both_websites() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("source");
    std::fs::create_dir_all(&root).unwrap();
    let mut registry = SourceRegistry::open(&root).unwrap();
    let imported = registry.import_rules_bytes(0, RULES).unwrap();
    assert_eq!(imported.added, 3);
    let snapshot = registry.snapshot();
    let ids = snapshot
        .user_sources
        .iter()
        .map(|source| source.id.clone())
        .collect();
    drop(registry);
    let seed = directory.path().join("catalog-seed.json");
    export_seed(
        Some(root.to_string_lossy().into_owned()),
        Some(imported.generation),
        ids,
        vec![],
        None,
        seed.to_string_lossy().into_owned(),
    )
    .unwrap();
    let target = directory.path().join("generated");
    std::fs::create_dir_all(&target).unwrap();
    initialize_seed(
        target.to_string_lossy().into_owned(),
        seed.to_string_lossy().into_owned(),
    )
    .unwrap();
    let restored = SourceRegistry::open(&target).unwrap().snapshot();
    let urls: Vec<_> = restored
        .user_sources
        .iter()
        .map(|source| source.share_url.as_str())
        .collect();
    assert!(urls.contains(&"https://example.com/"));
    assert!(urls.contains(&"https://example.org/"));
    assert_eq!(urls.len(), 3);
}
