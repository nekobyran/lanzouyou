//! Source registry persistence and editing regression tests.
use std::{fs, net::IpAddr};

use tempfile::tempdir_in;

use super::{
    validate_rules_url_with_resolver, CategoryDraft, CompositeDraft, CompositeMemberDraft,
    RegistryPageRequest, RetestResult, SourceDraft, SourceRegistry, SourceUpdateDraft,
};

fn temp_root() -> tempfile::TempDir {
    tempdir_in(std::env::temp_dir()).unwrap()
}

fn source(url: &str, title: &str) -> SourceDraft {
    SourceDraft {
        title: title.to_owned(),
        url: url.to_owned(),
        password: "secret-code".to_owned(),
        searchable: true,
        category_id: String::new(),
    }
}

#[test]
fn test_source_registry_requires_absolute_storage_root() {
    let error = SourceRegistry::open("relative/cache").unwrap_err();
    assert_eq!(error.code, "invalid_argument");
}

#[test]
fn test_source_registry_batch_import_is_cas_and_snapshot_is_password_free() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();

    let initial = registry.snapshot();
    assert_eq!(initial.generation, 0);
    assert_eq!(initial.baseline_count, 2_485);
    assert_eq!(initial.user_count, 0);

    let result = registry
        .batch_import(
            0,
            vec![
                source("https://lanzoui.com/b123", "One"),
                source("https://www.lanzoux.com/b123", "Duplicate"),
            ],
        )
        .unwrap();
    assert_eq!(result.generation, 1);
    assert_eq!(result.added, 1);
    assert_eq!(result.duplicates, 1);

    let serialized = serde_json::to_string(&registry.snapshot()).unwrap();
    assert!(!serialized.contains("secret-code"));
    assert!(!serialized.to_ascii_lowercase().contains("password"));

    let stale = registry
        .batch_import(0, vec![source("https://www.lanzoux.com/b456", "Stale")])
        .unwrap_err();
    assert_eq!(stale.code, "generation_conflict");
    assert_eq!(registry.snapshot().generation, 1);
}

#[test]
fn test_source_registry_page_merges_baseline_and_overlay_without_secrets() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    registry
        .batch_import(
            0,
            vec![source("https://www.lanzoux.com/custom-source", "Custom")],
        )
        .unwrap();

    let page = registry
        .page(RegistryPageRequest {
            cursor: String::new(),
            limit: 200,
            query: "Custom".to_owned(),
            category_id: "all".to_owned(),
            kind: "all".to_owned(),
            searchable: None,
            child_directory: None,
            built_in: None,
        })
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.sources[0].title, "Custom");
    let serialized = serde_json::to_string(&page).unwrap();
    assert!(!serialized.contains("secret-code"));
    assert!(!serialized.to_ascii_lowercase().contains("password"));
}

#[test]
fn test_source_registry_plain_import_preview_is_password_free_and_commit_is_cas() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let preview = registry
        .preview_import_text(
            0,
            "https://www.lanzoux.com/b-private secret-code\nnot-a-link\nhttps://www.lanzoux.com/b-private duplicate",
            "",
        )
        .unwrap();

    assert_eq!(preview.valid.len(), 1);
    assert_eq!(preview.duplicates.len(), 1);
    assert_eq!(preview.invalid.len(), 1);
    assert!(preview.valid[0].requires_code);
    let json = serde_json::to_string(&preview).unwrap();
    assert!(!json.contains("secret-code"));
    assert!(!json.contains(" duplicate\""));
    assert!(!json.to_ascii_lowercase().contains("\"password\":"));

    let committed = registry
        .commit_import_preview(0, &preview.preview_id)
        .unwrap();
    assert_eq!(committed.generation, 1);
    assert_eq!(committed.added, 1);
    assert_eq!(committed.duplicates, 1);
    assert_eq!(committed.invalid, 1);
    assert_eq!(
        registry
            .commit_import_preview(0, &preview.preview_id)
            .unwrap_err()
            .code,
        "generation_conflict"
    );
}

#[test]
fn test_source_registry_import_preview_expires_secret_bearing_state() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let preview = registry
        .preview_import_text(0, "https://www.lanzoux.com/preview-expiry private-code", "")
        .unwrap();
    registry
        .pending_imports
        .get_mut(&preview.preview_id)
        .unwrap()
        .created_at = std::time::Instant::now()
        .checked_sub(super::IMPORT_PREVIEW_TTL + std::time::Duration::from_secs(1))
        .unwrap();

    let error = registry
        .commit_import_preview(0, &preview.preview_id)
        .unwrap_err();

    assert_eq!(error.code, "preview_not_found");
    assert!(registry.pending_imports.is_empty());
}

#[test]
fn test_source_registry_batch_import_text_is_rust_owned_and_line_granular() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();

    let result = registry
        .batch_import_text(
            0,
            "https://lanzoui.com/text-one code-one\n\ninvalid line extra\nhttps://www.lanzoux.com/text-one code-two\nhttps://www.lanzoux.com/text-two",
            "",
        )
        .unwrap();

    assert_eq!(result.generation, 1);
    assert_eq!(result.added, 2);
    assert_eq!(result.duplicates, 1);
    assert_eq!(result.invalid, 1);
    assert_eq!(result.lines.len(), 4);
    assert_eq!(result.lines[0].line, 1);
    assert_eq!(result.lines[1].state, "invalid");
    assert_eq!(result.lines[2].state, "duplicate");
    assert_eq!(result.lines[3].state, "added");
    let json = serde_json::to_string(&result).unwrap();
    assert!(!json.contains("code-one"));
    assert!(!json.to_ascii_lowercase().contains("password"));
    assert!(registry
        .snapshot()
        .user_sources
        .iter()
        .all(|source| source.error_code.as_deref() == Some("not_tested")));
}

#[test]
fn test_source_registry_update_delete_and_category_membership_are_cas() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    registry
        .batch_import_text(
            0,
            "https://www.lanzoux.com/manage-one old-code\nhttps://www.lanzoux.com/manage-two",
            "",
        )
        .unwrap();
    let ids = registry
        .snapshot()
        .user_sources
        .iter()
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();
    registry
        .upsert_category(
            1,
            CategoryDraft {
                id: "tools".to_owned(),
                title: "Tools".to_owned(),
                source_ids: Vec::new(),
            },
        )
        .unwrap();
    registry
        .set_category_members(2, "tools", ids.clone())
        .unwrap();
    registry
        .update_source(
            3,
            SourceUpdateDraft {
                source_id: ids[0].clone(),
                title: "Renamed".to_owned(),
                searchable: true,
                access_code: Some("new-code".to_owned()),
            },
        )
        .unwrap();
    let page = registry
        .page(RegistryPageRequest {
            cursor: String::new(),
            limit: 100,
            query: "Renamed".to_owned(),
            category_id: "tools".to_owned(),
            kind: "official".to_owned(),
            searchable: Some(true),
            child_directory: None,
            built_in: Some(false),
        })
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.sources[0].title, "Renamed");

    let deleted = registry.delete_sources(4, vec![ids[0].clone()]).unwrap();
    assert_eq!(deleted.generation, 5);
    assert_eq!(deleted.removed, 1);
    assert_eq!(registry.snapshot().user_count, 1);
    assert_eq!(
        registry
            .update_source(
                4,
                SourceUpdateDraft {
                    source_id: ids[1].clone(),
                    title: "stale".to_owned(),
                    searchable: false,
                    access_code: None,
                },
            )
            .unwrap_err()
            .code,
        "generation_conflict"
    );
}

#[test]
fn test_source_registry_hiding_builtin_cleans_category_aliases() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let node = registry
        .baseline
        .registry_baseline_nodes()
        .into_iter()
        .find(|node| node.id != node.source_id)
        .expect("baseline contains separately addressed nodes");
    registry
        .upsert_category(
            0,
            CategoryDraft {
                id: "builtin-tools".to_owned(),
                title: "Built-in tools".to_owned(),
                source_ids: vec![node.id.clone()],
            },
        )
        .unwrap();

    let deleted = registry
        .delete_sources(1, vec![node.source_id.clone()])
        .unwrap();

    assert!(deleted.hidden > 0);
    assert!(registry.snapshot().categories[0].source_ids.is_empty());
}

#[test]
fn test_source_registry_cancelled_retest_removes_user_source() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    registry
        .batch_import_text(0, "https://www.lanzoux.com/cancelled-source", "")
        .unwrap();
    let source_id = registry.snapshot().user_sources[0].id.clone();

    let result = registry
        .commit_retests(
            1,
            vec![RetestResult {
                source_id: source_id.clone(),
                passed: false,
                error_code: Some("share_cancelled".to_owned()),
            }],
        )
        .unwrap();

    assert_eq!(result.generation, 2);
    assert_eq!(registry.snapshot().user_count, 0);
    assert!(registry
        .overlay
        .retests
        .iter()
        .all(|status| status.source_id != source_id));
}

#[test]
fn test_source_registry_cancelled_retest_hides_builtin_source() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let node = registry
        .baseline
        .registry_baseline_nodes()
        .into_iter()
        .next()
        .expect("baseline source exists");

    registry
        .commit_retests(
            0,
            vec![RetestResult {
                source_id: node.source_id.clone(),
                passed: false,
                error_code: Some("share_cancelled".to_owned()),
            }],
        )
        .unwrap();

    assert!(registry.overlay.hidden_baseline_ids.contains(&node.id));
    assert!(registry
        .overlay
        .retests
        .iter()
        .all(|status| status.source_id != node.source_id));
}

#[test]
fn selected_builtin_rule_export_retains_categories_on_import() {
    let root = temp_root();
    let export_root = temp_root();
    let destination = export_root.path().join("selected.json");
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let node = registry
        .baseline
        .registry_baseline_nodes()
        .into_iter()
        .find(|node| !node.share_url.is_empty())
        .expect("packaged remote root");
    registry
        .set_node_categories(0, &node.id, vec!["alpha".into(), "beta".into()])
        .unwrap();
    registry
        .export_rules(1, &destination, &[node.id], false, "", None)
        .expect("selected packaged source must export as v2");
    let bytes = fs::read(&destination).unwrap();
    let document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(document["version"], 2);
    let selected = document["sources"].as_array().unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0]["url"], node.share_url);
    let categories = selected[0]["categories"].as_array().unwrap();
    assert!(categories.iter().any(|value| value == "alpha"));
    assert!(categories.iter().any(|value| value == "beta"));
    let new_root = temp_root();
    let mut imported = SourceRegistry::open(new_root.path()).unwrap();
    let result = imported.import_rules_bytes(0, &bytes).unwrap();
    assert_eq!(result.invalid, 0);
    assert_eq!(result.duplicates, 1);
    assert!(!imported.overlay.baseline_categories.is_empty());
}

#[test]
fn selected_builtin_composite_member_categories_roundtrip() {
    let root = temp_root();
    let export_root = temp_root();
    let destination = export_root.path().join("composite.json");
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let composite = registry
        .baseline
        .registry_baseline_nodes()
        .into_iter()
        .find(|node| node.kind == super::CatalogNodeKind::Composite && node.has_children)
        .expect("packaged composite root");
    let page = registry
        .baseline
        .page(crate::library::CatalogPageRequest {
            parent_id: composite.id.clone(),
            limit: 200,
            ..Default::default()
        })
        .unwrap();
    let member = page.nodes.into_iter().next().expect("packaged member");
    registry
        .set_node_categories(0, &member.id, vec!["alpha".into(), "beta".into()])
        .unwrap();
    registry
        .export_rules(1, &destination, &[composite.id], false, "", None)
        .unwrap();
    let new_root = temp_root();
    let mut imported = SourceRegistry::open(new_root.path()).unwrap();
    imported
        .import_rules_bytes(0, &fs::read(destination).unwrap())
        .unwrap();
    let labels = imported
        .overlay
        .baseline_categories
        .iter()
        .find(|entry| entry.node_id == member.id)
        .expect("member labels carried under the original node ID");
    assert!(labels.categories.iter().any(|label| label == "alpha"));
    assert!(labels.categories.iter().any(|label| label == "beta"));
}

#[test]
fn test_source_registry_rule_export_is_sanitized_by_default_and_gated_for_credentials() {
    let root = temp_root();
    let export_root = temp_root();
    let safe_path = export_root.path().join("safe.json");
    let secret_path = export_root.path().join("secret.json");
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    registry
        .batch_import_text(0, "https://www.lanzoux.com/export-gated private-code", "")
        .unwrap();

    registry
        .export_rules(1, &safe_path, &[], false, "", None)
        .unwrap();
    assert!(!fs::read_to_string(&safe_path)
        .unwrap()
        .contains("private-code"));
    assert_eq!(
        registry
            .export_rules(1, &secret_path, &[], true, "wrong", None)
            .unwrap_err()
            .code,
        "credential_export_confirmation_required"
    );
    registry
        .export_rules(
            1,
            &secret_path,
            &[],
            true,
            "export-source-access-codes",
            None,
        )
        .unwrap();
    assert!(fs::read_to_string(&secret_path)
        .unwrap()
        .contains("private-code"));
}

#[test]
fn test_source_registry_rules_url_requires_https_public_addresses() {
    let public = validate_rules_url_with_resolver("https://rules.example/sources.json", |_| {
        Ok(vec!["93.184.216.34".parse::<IpAddr>().unwrap()])
    })
    .unwrap();
    assert_eq!(public.as_str(), "https://rules.example/sources.json");
    for value in [
        "http://rules.example/sources.json",
        "https://127.0.0.1/sources.json",
        "https://rules.example:8443/sources.json",
    ] {
        assert!(validate_rules_url_with_resolver(value, |_| {
            Ok(vec!["127.0.0.1".parse::<IpAddr>().unwrap()])
        })
        .is_err());
    }
}

#[test]
fn test_source_registry_category_and_composite_crud_are_atomic() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let imported = registry
        .batch_import(
            0,
            vec![source(
                "https://www.lanzoux.com/category-source",
                "Categorized",
            )],
        )
        .unwrap();
    let source_id = registry.snapshot().user_sources[0].id.clone();

    let category = registry
        .upsert_category(
            imported.generation,
            CategoryDraft {
                id: "tools".to_owned(),
                title: "Tools".to_owned(),
                source_ids: vec![source_id],
            },
        )
        .unwrap();
    assert_eq!(category.generation, 2);

    let composite = registry
        .upsert_composite(
            category.generation,
            CompositeDraft {
                id: String::new(),
                title: "Bundle".to_owned(),
                publisher: "Publisher".to_owned(),
                avatar_url: String::new(),
                description: "Description".to_owned(),
                members: vec![
                    CompositeMemberDraft::file("https://www.lanzoux.com/f10"),
                    CompositeMemberDraft::file("https://www.lanzoux.com/f20"),
                ],
            },
        )
        .unwrap();
    assert_eq!(composite.generation, 3);
    assert!(composite.source_id.starts_with("local:"));
    let snapshot = registry.snapshot();
    assert_eq!(snapshot.user_count, 2);
    assert_eq!(
        snapshot
            .user_sources
            .iter()
            .find(|source| source.id == composite.source_id)
            .and_then(|source| source.error_code.as_deref()),
        Some("not_tested")
    );

    let deleted = registry
        .delete_composite(composite.generation, &composite.source_id)
        .unwrap();
    assert_eq!(deleted.generation, 4);
    assert_eq!(registry.snapshot().user_count, 1);
}

#[test]
fn test_source_registry_composite_retest_plan_keeps_one_logical_owner() {
    let root = temp_root();
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    let composite = registry
        .upsert_composite(
            0,
            CompositeDraft {
                id: String::new(),
                title: "Retest Bundle".to_owned(),
                publisher: String::new(),
                avatar_url: String::new(),
                description: String::new(),
                members: vec![
                    CompositeMemberDraft::file("https://www.lanzoux.com/retest-a"),
                    CompositeMemberDraft::file("https://www.lanzoux.com/retest-b"),
                ],
            },
        )
        .unwrap();

    let plan = registry
        .retest_plan(1, std::slice::from_ref(&composite.source_id))
        .unwrap();
    assert_eq!(plan.units.len(), 2);
    assert!(plan
        .units
        .iter()
        .all(|unit| unit.owner_id == composite.source_id));
}

#[test]
fn test_source_registry_rules_roundtrip_restore_backup_and_reset() {
    let root = temp_root();
    let export_root = temp_root();
    let export_path = export_root.path().join("rules-v2.json");
    let mut registry = SourceRegistry::open(root.path()).unwrap();
    registry
        .batch_import(
            0,
            vec![source("https://www.lanzoux.com/export-source", "Export")],
        )
        .unwrap();

    let exported = registry
        .export_rules(
            1,
            &export_path,
            &[],
            true,
            "export-source-access-codes",
            None,
        )
        .unwrap();
    assert_eq!(exported.count, 1);
    assert_eq!(exported.generation, 1);

    let rules = fs::read_to_string(&export_path).unwrap();
    assert!(rules.contains("\"version\": 2"));
    assert!(rules.contains("secret-code"));

    let reset = registry.reset_all(1).unwrap();
    assert_eq!(reset.generation, 2);
    assert_eq!(registry.snapshot().user_count, 0);
    assert!(root.path().join("source-registry-v1.json.bak").is_file());

    let restored = registry.restore_backup(2).unwrap();
    assert_eq!(restored.generation, 3);
    assert_eq!(registry.snapshot().user_count, 1);

    let import_root = temp_root();
    let mut imported = SourceRegistry::open(import_root.path()).unwrap();
    let result = imported.import_rules(0, &export_path).unwrap();
    assert_eq!(result.added, 1);
    assert_eq!(imported.snapshot().user_count, 1);
}

#[test]
fn test_source_registry_rejects_unknown_overlay_fields_without_fallback() {
    let root = temp_root();
    fs::create_dir_all(root.path()).unwrap();
    fs::write(
        root.path().join("source-registry-v1.json"),
        r#"{"schemaVersion":1,"generation":0,"sources":[],"categories":[],"hiddenBaselineIds":[],"retests":[],"legacy":true}"#,
    )
    .unwrap();

    let error = SourceRegistry::open(root.path()).unwrap_err();
    assert_eq!(error.code, "parse_error");
}
