use super::*;
use serde_json::Value;

const MAX_SEED_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SeedRepository {
    github_url: String,
    metadata: Value,
    source_document: Value,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogSeed {
    version: u32,
    selected_root_ids: Vec<String>,
    recommended_root_ids: Vec<String>,
    rules: Value,
    builtin_root_ids: Vec<String>,
    categories: Vec<StoredCategory>,
    node_labels: Vec<StoredBaselineCategory>,
    repositories: Vec<SeedRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManualSeedSource {
    source_id: String,
    title: String,
    share_url: String,
    password: String,
    searchable: bool,
    recommended: bool,
}

fn empty_seed() -> CatalogSeed {
    CatalogSeed {
        version: 1,
        selected_root_ids: Vec::new(),
        recommended_root_ids: Vec::new(),
        rules: json!({"version":2,"sources":[]}),
        builtin_root_ids: Vec::new(),
        categories: Vec::new(),
        node_labels: Vec::new(),
        repositories: Vec::new(),
    }
}

fn parse_rules(value: &Value) -> CoreResult<RuleDocument> {
    let bytes = serde_json::to_vec(value).map_err(|_| CoreError::parse("来源规则无效"))?;
    validate_market_source_bytes(&bytes)?;
    serde_json::from_value(value.clone()).map_err(|_| CoreError::parse("来源规则无效"))
}

pub(super) fn baseline_nodes() -> CoreResult<Vec<CatalogNode>> {
    let catalog = builtin_catalog()?;
    let mut nodes = Vec::new();
    let mut parents = VecDeque::from([String::new()]);
    while let Some(parent_id) = parents.pop_front() {
        let mut cursor = String::new();
        loop {
            let page = catalog.page(super::super::catalog::CatalogPageRequest {
                parent_id: parent_id.clone(),
                cursor,
                limit: 200,
                ..Default::default()
            })?;
            for node in page.nodes {
                if node.has_children {
                    parents.push_back(node.id.clone());
                }
                nodes.push(node);
            }
            if !page.has_more {
                break;
            }
            cursor = page.next_cursor;
        }
    }
    Ok(nodes)
}

impl SourceRegistry {
    pub(super) fn builtin_rule(&self, id: &str) -> CoreResult<StoredSource> {
        let nodes = baseline_nodes()?;
        let root = nodes
            .iter()
            .find(|node| node.id == id && node.parent_id.is_empty())
            .ok_or_else(|| CoreError::invalid("内置来源根不存在"))?;
        let kind = if root.kind == CatalogNodeKind::Composite {
            1
        } else {
            0
        };
        let password = if root.share_url.is_empty() {
            String::new()
        } else {
            self.baseline.target(&root.id)?.password
        };
        let mut members = Vec::new();
        let prefix = format!("{}#", root.id);
        for node in nodes.iter().filter(|node| node.id.starts_with(&prefix)) {
            let member_id = node.id.strip_prefix(&prefix).unwrap_or_default();
            let parent = if node.parent_id == root.id {
                ""
            } else {
                node.parent_id.strip_prefix(&prefix).unwrap_or_default()
            };
            let member_kind = match node.kind {
                CatalogNodeKind::Folder => 3,
                CatalogNodeKind::RemoteSource => 2,
                _ => 1,
            };
            let password = if node.share_url.is_empty() {
                String::new()
            } else {
                self.baseline.target(&node.id)?.password
            };
            members.push(json!({"kind":member_kind,"id":member_id,"parent":parent,"title":node.title,
                "url":node.share_url,"password":password,"searchable":node.searchable,"icon":node.icon_url,
                "size":node.size,"time":node.time,"categories":self.node_labels(node)}));
        }
        let mut source: StoredSource = serde_json::from_value(json!({"v":2,"id":root.id,"kind":kind,
            "title":root.title,"url":root.share_url,"password":password,"publisher":root.publisher,
            "avatar":root.avatar_url,"description":root.description,"searchable":root.searchable,
            "childDirectory":root.child_directory,"originPath":root.origin_path,"originUrl":root.origin_url,
            "categories":self.node_labels(root),"members":members}))
            .map_err(|_| CoreError::parse("内置来源无法导出"))?;
        validate_stored_source(&mut source)?;
        Ok(source)
    }
}

fn selected_nodes(seed: &CatalogSeed, rules: &RuleDocument) -> CoreResult<HashSet<String>> {
    let baseline = baseline_nodes()?;
    let roots: HashSet<_> = baseline
        .iter()
        .filter(|node| node.parent_id.is_empty())
        .map(|node| node.id.as_str())
        .collect();
    let selected: HashSet<_> = seed.selected_root_ids.iter().map(String::as_str).collect();
    let builtin: HashSet<_> = seed.builtin_root_ids.iter().map(String::as_str).collect();
    if selected.is_empty()
        || selected.len() != seed.selected_root_ids.len()
        || builtin.len() != seed.builtin_root_ids.len()
        || !builtin
            .iter()
            .all(|id| roots.contains(id) && selected.contains(id))
    {
        return Err(CoreError::invalid("种子选择的内置根无效"));
    }
    let mut nodes: HashSet<String> = builtin.iter().map(|id| (*id).to_owned()).collect();
    for node in &baseline {
        if nodes.contains(&node.parent_id) {
            nodes.insert(node.id.clone());
        }
    }
    let mut source_ids = HashSet::new();
    let mut content: HashSet<String> = baseline
        .iter()
        .filter(|node| builtin.contains(node.id.as_str()) && !node.share_url.is_empty())
        .map(catalog_node_content_key)
        .collect();
    for source in &rules.sources {
        if !selected.contains(source.id.as_str())
            || builtin.contains(source.id.as_str())
            || !source_ids.insert(source.id.as_str())
            || !content.insert(source_content_key(source))
        {
            return Err(CoreError::invalid("种子来源重复或未选择"));
        }
        nodes.insert(source.id.clone());
        for member in &source.members {
            nodes.insert(catalog_overlay::overlay_member_id(source, member));
        }
    }
    if selected.len() != builtin.len() + source_ids.len() {
        return Err(CoreError::invalid("种子根身份不匹配"));
    }
    let mut repositories = HashSet::new();
    for repository in &seed.repositories {
        if !repositories.insert(repository.github_url.as_str())
            || !rules
                .sources
                .iter()
                .any(|source| source.kind == 4 && source.id == repository.github_url)
        {
            return Err(CoreError::invalid("种子仓库不匹配"));
        }
        crate::lzpmarket::validate_seed_repository(
            &repository.github_url,
            &repository.metadata,
            &repository.source_document,
        )?;
        let document = parse_rules(&repository.source_document)?;
        for source in &document.sources {
            let id = format!(
                "{}::source::{}",
                repository.github_url,
                URL_SAFE_NO_PAD.encode(source.id.as_bytes())
            );
            nodes.insert(id.clone());
            let mut projected = source.clone();
            projected.id = id;
            for member in &source.members {
                nodes.insert(catalog_overlay::overlay_member_id(&projected, member));
            }
        }
    }
    if repositories.len()
        != rules
            .sources
            .iter()
            .filter(|source| source.kind == 4)
            .count()
    {
        return Err(CoreError::invalid("种子仓库缺少完整快照"));
    }
    Ok(nodes)
}

fn validate_seed(seed: &CatalogSeed) -> CoreResult<()> {
    if seed.version != 1 {
        return Err(CoreError::invalid("种子版本无效"));
    }
    let rules = parse_rules(&seed.rules)?;
    if rules.sources.len() > MAX_USER_SOURCES {
        return Err(CoreError::invalid("种子来源过多"));
    }
    let nodes = selected_nodes(seed, &rules)?;
    let selected: HashSet<_> = seed.selected_root_ids.iter().collect();
    let recommended: HashSet<_> = seed.recommended_root_ids.iter().collect();
    if recommended.len() != seed.recommended_root_ids.len() || !recommended.is_subset(&selected) {
        return Err(CoreError::invalid("推荐来源不属于所选根"));
    }
    let mut labels = HashSet::new();
    for entry in &seed.node_labels {
        if !nodes.contains(&entry.node_id) || !labels.insert(&entry.node_id) {
            return Err(CoreError::invalid("种子节点分类无效"));
        }
        categories::validated(&entry.categories)?;
    }
    let mut ids = HashSet::new();
    for category in &seed.categories {
        validate_identifier(&category.id, "categoryId")?;
        validate_text(&category.title, 80, false, "分类标题")?;
        if !ids.insert(&category.id) || category.source_ids.iter().any(|id| !nodes.contains(id)) {
            return Err(CoreError::invalid("种子分类关联无效"));
        }
    }
    if seed.categories.len() > MAX_CATEGORIES
        || seed.node_labels.len() > MAX_NODE_CATEGORY_OVERRIDES
    {
        return Err(CoreError::invalid("种子分类数量过多"));
    }
    Ok(())
}

fn load_seed(path: &Path) -> CoreResult<CatalogSeed> {
    let path = validate_absolute_path(path, "seedPath")?;
    let bytes = read_bounded(&path, MAX_SEED_BYTES)?;
    let seed: CatalogSeed =
        serde_json::from_slice(&bytes).map_err(|_| CoreError::parse("目录种子格式无效"))?;
    validate_seed(&seed)?;
    Ok(seed)
}

pub(crate) fn validate_catalog_seed_file(path: &Path) -> CoreResult<Vec<u8>> {
    let path = validate_absolute_path(path, "seedPath")?;
    let bytes = read_bounded(&path, MAX_SEED_BYTES)?;
    let seed: CatalogSeed =
        serde_json::from_slice(&bytes).map_err(|_| CoreError::parse("目录种子格式无效"))?;
    validate_seed(&seed)?;
    Ok(bytes)
}

fn write_seed(path: &Path, seed: &CatalogSeed) -> CoreResult<()> {
    validate_seed(seed)?;
    let bytes = serde_json::to_vec(seed).map_err(|_| CoreError::parse("目录种子序列化失败"))?;
    if bytes.len() as u64 > MAX_SEED_BYTES {
        return Err(CoreError::invalid("目录种子超过 64 MiB"));
    }
    atomic_write(
        &validate_absolute_path(path, "destinationPath")?,
        &bytes,
        false,
    )
}

pub(crate) fn export_seed(
    storage_root: Option<String>,
    expected_generation: Option<u64>,
    source_ids: Vec<String>,
    manual_sources: Vec<ManualSeedSource>,
    base_seed_path: Option<String>,
    destination_path: String,
) -> CoreResult<Value> {
    let base = base_seed_path.as_deref().unwrap_or("").trim();
    if !base.is_empty() && !source_ids.is_empty() {
        return Err(CoreError::invalid("冻结种子与来源选择不能同时提供"));
    }
    if base.is_empty() && source_ids.is_empty() && manual_sources.is_empty() {
        return Err(CoreError::invalid("请选择来源"));
    }
    let mut seed = if !base.is_empty() {
        load_seed(Path::new(base))?
    } else {
        empty_seed()
    };
    if !source_ids.is_empty() {
        let root = storage_root
            .as_deref()
            .ok_or_else(|| CoreError::invalid("缺少 storageRoot"))?;
        let generation =
            expected_generation.ok_or_else(|| CoreError::invalid("缺少 expectedGeneration"))?;
        with_registry(root, |registry| {
            registry.ensure_generation(generation)?;
            let baseline = registry.baseline.registry_baseline_nodes();
            let mut rules = Vec::new();
            let mut selected = HashSet::new();
            for id in &source_ids {
                if !selected.insert(id.clone()) {
                    return Err(CoreError::invalid("来源选择重复"));
                }
                if baseline.iter().any(|node| node.id == *id) {
                    if registry.overlay.hidden_baseline_ids.contains(id) {
                        return Err(CoreError::invalid("来源已隐藏"));
                    }
                    seed.builtin_root_ids.push(id.clone());
                } else {
                    let source = registry
                        .overlay
                        .sources
                        .iter()
                        .find(|source| source.id == *id)
                        .ok_or_else(|| CoreError::invalid("来源选择不是根节点"))?
                        .clone();
                    if source.kind == 4 {
                        let value = crate::lzpmarket::export_seed_repository(root, &source.url)?;
                        seed.repositories.push(
                            serde_json::from_value(value)
                                .map_err(|_| CoreError::parse("仓库快照无效"))?,
                        );
                    }
                    rules.push(source);
                }
                seed.selected_root_ids.push(id.clone());
            }
            seed.rules = serde_json::to_value(RuleDocument {
                version: RULE_VERSION,
                sources: rules,
            })
            .map_err(|_| CoreError::parse("来源规则无效"))?;
            let rules = parse_rules(&seed.rules)?;
            let nodes = selected_nodes(&seed, &rules)?;
            let baseline_nodes = baseline_nodes()?;
            seed.categories = registry
                .overlay
                .categories
                .iter()
                .filter_map(|category| {
                    let mut copy = category.clone();
                    copy.source_ids = copy
                        .source_ids
                        .iter()
                        .filter_map(|id| {
                            if nodes.contains(id) {
                                return Some(id.clone());
                            }
                            baseline_nodes
                                .iter()
                                .find(|node| {
                                    nodes.contains(&node.id)
                                        && node.parent_id.is_empty()
                                        && node.source_id == *id
                                })
                                .map(|node| node.id.clone())
                        })
                        .collect();
                    (!copy.source_ids.is_empty()).then_some(copy)
                })
                .collect();
            let labels: Vec<StoredBaselineCategory> = registry
                .overlay
                .baseline_categories
                .iter()
                .filter_map(|entry| {
                    if nodes.contains(&entry.node_id) {
                        return Some(entry.clone());
                    }
                    baseline_nodes
                        .iter()
                        .find(|node| {
                            nodes.contains(&node.id)
                                && baseline_categories::matches_alias(
                                    entry,
                                    &node.id,
                                    &node.source_id,
                                    &node.share_url,
                                )
                        })
                        .map(|node| {
                            StoredBaselineCategory::new(node.id.clone(), entry.categories.clone())
                        })
                })
                .collect();
            for entry in labels {
                if let Some(existing) = seed
                    .node_labels
                    .iter_mut()
                    .find(|item| item.node_id == entry.node_id)
                {
                    existing.absorb_labels(&entry.categories);
                } else {
                    seed.node_labels.push(entry);
                }
            }
            Ok(())
        })?;
    }
    let mut rules = parse_rules(&seed.rules)?;
    for manual in manual_sources {
        let mut id = manual.source_id.bytes();
        if manual.source_id.len() < 2
            || manual.source_id.len() > 64
            || !id.next().is_some_and(|byte| byte.is_ascii_lowercase())
            || !id.all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
            || manual.title.trim().is_empty()
            || manual.title.chars().count() > 80
        {
            return Err(CoreError::invalid("手工来源身份或标题无效"));
        }
        let mut source: StoredSource = serde_json::from_value(json!({"v":2,"id":manual.source_id,"kind":0,"title":manual.title,"url":manual.share_url,"password":manual.password,"searchable":manual.searchable}))
            .map_err(|_| CoreError::invalid("手工来源无效"))?;
        validate_stored_source(&mut source)?;
        if manual.recommended {
            seed.recommended_root_ids.push(source.id.clone());
        }
        seed.selected_root_ids.push(source.id.clone());
        rules.sources.push(source);
    }
    seed.rules = serde_json::to_value(rules).map_err(|_| CoreError::parse("来源规则无效"))?;
    write_seed(Path::new(&destination_path), &seed)?;
    Ok(
        json!({"destinationPath":destination_path,"rootCount":seed.selected_root_ids.len(),"sourceCount":seed.rules["sources"].as_array().map_or(0, Vec::len),"repositoryCount":seed.repositories.len(),"recommendedRootIds":seed.recommended_root_ids}),
    )
}

fn clear_codes(value: &mut Value) -> CoreResult<()> {
    let sources = value
        .get_mut("sources")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| CoreError::parse("来源规则无效"))?;
    for source in sources {
        if let Some(object) = source.as_object_mut() {
            if object.contains_key("password") {
                object.insert("password".into(), Value::String(String::new()));
            }
            if let Some(members) = object.get_mut("members").and_then(Value::as_array_mut) {
                for member in members {
                    if let Some(object) = member.as_object_mut() {
                        if object.contains_key("password") {
                            object.insert("password".into(), Value::String(String::new()));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn redact_seed(source_path: String, destination_path: String) -> CoreResult<Value> {
    let mut seed = load_seed(Path::new(&source_path))?;
    clear_codes(&mut seed.rules)?;
    for repository in &mut seed.repositories {
        clear_codes(&mut repository.source_document)?;
    }
    write_seed(Path::new(&destination_path), &seed)?;
    Ok(
        json!({"destinationPath":destination_path,"rootCount":seed.selected_root_ids.len(),"repositoryCount":seed.repositories.len()}),
    )
}

pub(crate) fn initialize_seed(storage_root: String, seed_path: String) -> CoreResult<Value> {
    let _workspace_guard = super::super::workspace::WORKSPACE_WRITES
        .lock()
        .map_err(|_| CoreError::new("workspace_busy", "软件库工作区繁忙", true))?;
    with_registry(&storage_root, |registry| {
        let overlay_path = registry.root.join(OVERLAY_FILE);
        if overlay_path.exists() || registry.root.join("data/library/workspace.json").exists() {
            return Ok(
                json!({"initialized":false,"publishedScope":registry.overlay.published_scope,"recommendedRootIds":registry.overlay.recommended_root_ids}),
            );
        }
        let seed = load_seed(Path::new(&seed_path))?;
        let rules = parse_rules(&seed.rules)?;
        for repository in &seed.repositories {
            crate::lzpmarket::install_seed_repository(
                &storage_root,
                &repository.github_url,
                &repository.metadata,
                &repository.source_document,
            )?;
        }
        let mut next = registry.overlay.clone();
        next.sources = rules.sources;
        next.categories = seed.categories;
        next.baseline_categories = seed.node_labels;
        next.hidden_baseline_ids = registry
            .baseline
            .registry_baseline_nodes()
            .into_iter()
            .filter(|node| !seed.builtin_root_ids.contains(&node.id))
            .map(|node| node.id)
            .collect();
        next.published_scope = true;
        next.recommended_root_ids = seed.recommended_root_ids;
        next.generation += 1;
        registry.commit(next)?;
        Ok(
            json!({"initialized":true,"publishedScope":true,"recommendedRootIds":registry.overlay.recommended_root_ids}),
        )
    })
}
