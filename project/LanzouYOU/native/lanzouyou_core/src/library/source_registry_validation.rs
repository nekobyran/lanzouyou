//! v2 source document validation for the source registry.
//!
//! This module owns the one current `version: 2` rule set. It is a pure
//! function over a decoded document: it never touches the network, never reads
//! a file, and never invents a field the author did not publish. Two entry
//! points share the same logic:
//!
//! * [`validate_stored_source`] validates and canonicalizes one in-memory
//!   source (used when the app builds a composite locally);
//! * [`validate_market_source_bytes`] strictly decodes a whole document and
//!   validates every node, without skipping a bad one.
//!
//! The rules follow `docs/lzpmarket-protocol.md` and the production market
//! validator in `lanzouyou-market/src/market_repositories/source_doc.rs`:
//! `v: 2`, root `kind` in `0..=4`, member `kind` in `1..=4`, a stable
//! non-empty `id` (at most 256 chars) plus a `parent` reference for members,
//! NFKC-folded categories, and an 8 MiB / 200000 node ceiling. A root `id` is
//! the author's stable identity and is preserved as written; only a `kind: 4`
//! GitHub container folds both `id` and `url` into the canonical repository
//! root. A local `kind: 3` folder carries no link.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::error::{CoreError, CoreResult};

use super::categories::{self, apply_automatic, CategoryKinds};
use super::{
    normalize_source_url, normalize_web_source_url, RuleDocument, StoredMember, StoredSource,
};

/// The published v2 plaintext ceiling, matching the market codec.
const MAX_RULE_BYTES: usize = 8 * 1024 * 1024;
/// Bounded total node count across every source (roots plus descendants).
const MAX_NODES: usize = 200_000;
/// Bounded member nesting, matching the production server depth rule.
const MAX_MEMBER_DEPTH: usize = 32;

const RULE_VERSION: u32 = 2;

const MAX_ID_CHARS: usize = 256;
const MAX_TITLE_CHARS: usize = 512;
const MAX_URL_CHARS: usize = 1024;
const MAX_ICON_CHARS: usize = 2_048;
const MAX_OPTIONAL_TEXT_CHARS: usize = 1_024;
const MAX_VERSION_CHARS: usize = 120;
const MAX_PASSWORD_CHARS: usize = 64;
const MAX_ERROR_CHARS: usize = 256;
const MAX_SIZE_CHARS: usize = 128;
const MAX_DESCRIPTION_CHARS: usize = 4_000;

/// Validates and canonicalizes one already-decoded source in place.
///
/// The caller owns document-level concerns (unique root ids and the node
/// ceiling); this function owns everything inside a single source.
pub(super) fn validate_stored_source(source: &mut StoredSource) -> CoreResult<()> {
    if source.v != RULE_VERSION || source.kind > 4 {
        return Err(CoreError::parse("来源规则版本或 kind 无效"));
    }
    validate_text(&source.title, MAX_TITLE_CHARS, true, "来源标题")?;
    validate_text(&source.password, MAX_PASSWORD_CHARS, true, "来源访问码")?;
    validate_text(&source.error, MAX_ERROR_CHARS, true, "来源错误")?;
    validate_text(
        &source.publisher,
        MAX_OPTIONAL_TEXT_CHARS,
        true,
        "来源发布者",
    )?;
    validate_text(&source.avatar, MAX_ICON_CHARS, true, "来源头像")?;
    validate_text(&source.icon, MAX_ICON_CHARS, true, "来源图标")?;
    validate_text(
        &source.repository_version,
        MAX_VERSION_CHARS,
        true,
        "仓库版本",
    )?;
    validate_text(
        &source.repository_version_mode,
        MAX_VERSION_CHARS,
        true,
        "仓库版本模式",
    )?;
    validate_description(&source.description, "来源简介")?;
    validate_text(&source.origin_path, MAX_TITLE_CHARS, true, "来源路径")?;
    validate_text(&source.origin_url, MAX_ICON_CHARS, true, "来源原始地址")?;
    validate_text(&source.parent_id, MAX_ID_CHARS, true, "来源父级")?;
    source.categories = categories::validated(&source.categories)?;

    match source.kind {
        4 => {
            // A `kind: 4` container carries the canonical GitHub repository root
            // in both `id` and `url` and never declares members of its own.
            let canonical = crate::lzpmarket::canonical_target(&source.url)
                .map(|target| target.canonical)
                .map_err(|_| CoreError::parse("GitHub 仓库容器必须使用规范仓库根链接"))?;
            if !source.id.is_empty() && source.id != canonical {
                return Err(CoreError::parse("GitHub 仓库容器 id 必须是规范仓库链接"));
            }
            source.id = canonical.clone();
            source.url = canonical;
            if !source.members.is_empty() {
                return Err(CoreError::parse("GitHub 仓库容器不能包含 members"));
            }
            source.password.clear();
        }
        3 => {
            // A plain web source keeps the author's stable id; only the address
            // is normalized.
            validate_id(&source.id, "网页来源 id")?;
            validate_text(&source.url, MAX_URL_CHARS, false, "网页来源地址")?;
            source.url = normalize_web_source_url(&source.url)?;
        }
        1 => {
            // A composite keeps any non-empty stable id; `local:` is only what
            // the editor generates, not a read-time requirement.
            validate_id(&source.id, "自建合集 id")?;
            validate_text(&source.url, MAX_URL_CHARS, true, "合集地址")?;
            source.password.clear();
        }
        _ => {
            // Lanzou directory / single software. The id stays the author's; the
            // share address is normalized so dedup and browsing share one key.
            validate_id(&source.id, "来源 id")?;
            validate_text(&source.url, MAX_URL_CHARS, false, "来源地址")?;
            source.url = normalize_source_url(&source.url)?;
        }
    }

    let mut folders = HashSet::new();
    let mut ids = HashSet::new();
    for member in &mut source.members {
        if !(1..=4).contains(&member.kind) {
            return Err(CoreError::parse("来源成员 kind 无效"));
        }
        validate_id(&member.id, "成员 id")?;
        if !ids.insert(member.id.clone()) {
            return Err(CoreError::parse("来源成员 id 重复"));
        }
        validate_text(&member.parent_id, MAX_ID_CHARS, true, "成员父级")?;
        validate_text(&member.password, MAX_PASSWORD_CHARS, true, "成员访问码")?;
        validate_text(&member.title, MAX_TITLE_CHARS, true, "成员标题")?;
        validate_text(&member.icon_url, MAX_ICON_CHARS, true, "成员图标")?;
        validate_text(&member.error, MAX_ERROR_CHARS, true, "成员错误")?;
        validate_text(&member.size, MAX_SIZE_CHARS, true, "成员大小")?;
        validate_text(&member.time, MAX_SIZE_CHARS, true, "成员时间")?;
        validate_description(&member.description, "成员简介")?;
        member.categories = categories::validated(&member.categories)?;

        if member.kind == 3 {
            if !member.url.trim().is_empty() || !member.password.trim().is_empty() {
                return Err(CoreError::parse("本地文件夹成员不能带远程地址或访问码"));
            }
            member.url.clear();
            folders.insert(member.id.clone());
        } else {
            member.url = normalize_member_url(&member.url)?;
        }
    }

    for member in &source.members {
        if !member.parent_id.is_empty() && !folders.contains(&member.parent_id) {
            return Err(CoreError::parse("来源成员 parent 不存在或不是文件夹"));
        }
    }
    ensure_member_forest(&source.members)?;

    apply_source_automatic(source)
}

/// Strictly decodes a full v2 document and validates every node.
///
/// Unlike an import that tolerates individual bad sources, this performs a
/// complete check and fails the whole document on the first problem, so it is
/// suitable for a market-side verification pass.
pub(crate) fn validate_market_source_bytes(bytes: &[u8]) -> CoreResult<()> {
    if bytes.len() > MAX_RULE_BYTES {
        return Err(CoreError::invalid("源文档不能超过 8 MiB"));
    }
    let document: RuleDocument =
        serde_json::from_slice(bytes).map_err(|_| CoreError::parse("仅支持严格的 v2 来源规则"))?;
    if document.version != RULE_VERSION {
        return Err(CoreError::parse("仅支持严格的 v2 来源规则"));
    }
    let mut roots = HashSet::new();
    let mut nodes = 0usize;
    for mut source in document.sources {
        validate_stored_source(&mut source)?;
        if !roots.insert(source.id.clone()) {
            return Err(CoreError::parse("来源规则存在重复的来源 id"));
        }
        nodes = nodes.saturating_add(1).saturating_add(source.members.len());
        if nodes > MAX_NODES {
            return Err(CoreError::parse("来源规则节点数超过 200000"));
        }
    }
    Ok(())
}

/// Normalizes one composition member link: a Lanzou share link goes through the
/// share parser, every other public page keeps its own normalized HTTP(S) form.
fn normalize_member_url(value: &str) -> CoreResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(CoreError::parse("来源成员缺少地址"));
    }
    if trimmed.chars().count() > MAX_URL_CHARS || trimmed.chars().any(char::is_control) {
        return Err(CoreError::invalid("来源成员地址格式无效"));
    }
    if url_is_lanzou(trimmed) {
        normalize_source_url(trimmed)
    } else {
        normalize_web_source_url(trimmed)
    }
}

fn url_is_lanzou(value: &str) -> bool {
    url_host(value).is_some_and(|host| crate::library::url::is_lanzou_host(&host))
}

fn url_host(value: &str) -> Option<String> {
    let rest = value
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(value);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = authority.split(':').next().unwrap_or_default();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Rejects a member parent graph that contains a cycle or nests past the
/// production depth ceiling.
fn ensure_member_forest(members: &[StoredMember]) -> CoreResult<()> {
    let index = members
        .iter()
        .enumerate()
        .map(|(slot, member)| (member.id.as_str(), slot))
        .collect::<HashMap<_, _>>();
    let mut depth = vec![0usize; members.len()];
    for slot in 0..members.len() {
        if depth[slot] != 0 {
            continue;
        }
        let mut path = Vec::new();
        let mut cursor = slot;
        let base = loop {
            if depth[cursor] != 0 {
                break depth[cursor];
            }
            if path.contains(&cursor) {
                return Err(CoreError::parse("来源成员层级存在循环"));
            }
            path.push(cursor);
            if path.len() > MAX_MEMBER_DEPTH {
                return Err(CoreError::parse("来源成员层级过深"));
            }
            if members[cursor].parent_id.is_empty() {
                break 0;
            }
            match index.get(members[cursor].parent_id.as_str()) {
                Some(next) => cursor = *next,
                None => return Err(CoreError::parse("来源成员 parent 不存在")),
            }
        };
        let mut level = base;
        for node in path.into_iter().rev() {
            level += 1;
            if level > MAX_MEMBER_DEPTH {
                return Err(CoreError::parse("来源成员层级过深"));
            }
            depth[node] = level;
        }
    }
    Ok(())
}

/// Mirrors the shared `normalizeSourceCategories` for one source: every
/// member's automatic labels come from its own link, the bits propagate up the
/// parent chain, and the source aggregates them. A `kind: 4` container keeps
/// only its own normalized labels, so it never gains `非蓝奏云源` from the GitHub
/// link and never aggregates its descendants.
fn apply_source_automatic(source: &mut StoredSource) -> CoreResult<()> {
    if source.kind == 4 {
        source.categories = categories::validated(&source.categories)?;
        return Ok(());
    }
    let mut types = Vec::with_capacity(source.members.len());
    let mut nodes: HashMap<&str, usize> = HashMap::with_capacity(source.members.len());
    for (index, member) in source.members.iter().enumerate() {
        nodes.insert(member.id.as_str(), index);
        types.push(if member.kind == 3 {
            0
        } else {
            category_link_kinds(&member.url)
        });
    }
    let mut pending = VecDeque::new();
    for (index, kinds) in types.iter().enumerate() {
        if *kinds != 0 {
            pending.push_back(index);
        }
    }
    while let Some(child) = pending.pop_front() {
        let Some(parent) = nodes.get(source.members[child].parent_id.as_str()).copied() else {
            continue;
        };
        let combined = types[parent] | types[child];
        if combined != types[parent] {
            types[parent] = combined;
            pending.push_back(parent);
        }
    }
    let mut root = if source.kind == 1 {
        0
    } else {
        category_link_kinds(&source.url)
    };
    for (index, member) in source.members.iter_mut().enumerate() {
        apply_automatic(&mut member.categories, types[index]);
        root |= types[index];
    }
    apply_automatic(&mut source.categories, root);
    Ok(())
}

/// The automatic kind bits for one link: `0` for no link, `蓝奏云源` for a Lanzou
/// share link and `非蓝奏云源` for any other public page.
fn category_link_kinds(url: &str) -> u8 {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return 0;
    }
    if url_is_lanzou(trimmed) {
        CategoryKinds::LANZOU
    } else if url_host(trimmed).is_some() {
        CategoryKinds::OTHER
    } else {
        0
    }
}

fn validate_id(value: &str, label: &str) -> CoreResult<()> {
    if value.trim().is_empty()
        || value.chars().count() > MAX_ID_CHARS
        || value.chars().any(char::is_control)
    {
        return Err(CoreError::invalid(format!("{label}无效")));
    }
    Ok(())
}

// Descriptions are free text in the shared v2 document. The official source
// contains multiline descriptions and preserved upstream formatting characters;
// JSON carries those losslessly, while URLs and identifiers keep stricter rules.
fn validate_description(value: &str, label: &str) -> CoreResult<()> {
    if value.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(CoreError::invalid(format!("{label}超过长度上限")));
    }
    Ok(())
}

fn validate_text(value: &str, max: usize, allow_empty: bool, label: &str) -> CoreResult<()> {
    if (!allow_empty && value.trim().is_empty())
        || value.chars().count() > max
        || value.chars().any(char::is_control)
    {
        return Err(CoreError::invalid(format!("{label}格式无效")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_and_member_descriptions_preserve_published_free_text() {
        let description = "第一行\n第二行\r\n\t上游格式\u{0014}保留";
        let mut root = source("descriptions", 1);
        root.description = description.to_owned();
        let mut child = member("one", "", 1);
        child.url = "https://www.lanzoux.com/idescription".to_owned();
        child.description = description.to_owned();
        root.members.push(child);
        validate_stored_source(&mut root).unwrap();
        assert_eq!(root.description, description);
        assert_eq!(root.members[0].description, description);
        let bytes = serde_json::to_vec(&serde_json::json!({"version":2,"sources":[root]})).unwrap();
        validate_market_source_bytes(&bytes).unwrap();
    }

    fn doc(sources: &str) -> Vec<u8> {
        format!(r#"{{"version":2,"sources":[{sources}]}}"#).into_bytes()
    }

    fn source(id: &str, kind: u8) -> StoredSource {
        StoredSource {
            v: 2,
            id: id.to_owned(),
            kind,
            title: String::new(),
            url: String::new(),
            password: String::new(),
            searchable: false,
            error: String::new(),
            publisher: String::new(),
            avatar: String::new(),
            icon: String::new(),
            repository_version: String::new(),
            repository_version_mode: String::new(),
            description: String::new(),
            child_directory: false,
            origin_path: String::new(),
            origin_url: String::new(),
            parent_id: String::new(),
            overlay: false,
            metadata_override: false,
            categories: Vec::new(),
            members: Vec::new(),
        }
    }

    fn member(id: &str, parent: &str, kind: u8) -> StoredMember {
        StoredMember {
            kind,
            id: id.to_owned(),
            parent_id: parent.to_owned(),
            url: String::new(),
            password: String::new(),
            icon_url: String::new(),
            error: String::new(),
            searchable: false,
            lightweight: false,
            title: String::new(),
            size: String::new(),
            time: String::new(),
            description: String::new(),
            categories: Vec::new(),
        }
    }

    #[test]
    fn stable_chinese_ids_and_parent_chain_are_preserved() {
        // A composite root keeps an arbitrary stable id and one web member whose
        // parent names a local folder. No `local:` or `url` shape is required.
        let mut root = source("合集-工具", 1);
        let mut folder = member("文件夹", "", 3);
        folder.title = "辅助工具".to_owned();
        let mut child = member("条目一", "文件夹", 1);
        child.url = "https://www.lanzoux.com/b00abc".to_owned();
        root.members = vec![folder, child];
        validate_stored_source(&mut root).expect("valid composite");
        assert_eq!(root.id, "合集-工具");
        assert_eq!(root.members[0].id, "文件夹");
        assert_eq!(root.members[1].parent_id, "文件夹");
        assert_eq!(root.members[1].url, "https://www.lanzoux.com/b00abc");
        assert!(root.categories.iter().any(|label| label == "蓝奏云源"));
    }

    #[test]
    fn empty_and_single_member_composites_are_accepted() {
        let mut empty = source("empty", 1);
        validate_stored_source(&mut empty).expect("0 members allowed");
        let mut single = source("single", 1);
        let mut only = member("仅一条", "", 3);
        only.title = "唯一文件夹".to_owned();
        single.members = vec![only];
        validate_stored_source(&mut single).expect("1 member allowed");
    }

    #[test]
    fn web_source_and_composite_get_automatic_web_labels() {
        // kind 3 root: a non-Lanzou public page must be `非蓝奏云源` and keep its
        // own address, not be forced through the Lanzou parser.
        let mut web = source("网页-底部", 3);
        web.title = "示例站".to_owned();
        web.url = "https://example.com/page".to_owned();
        validate_stored_source(&mut web).expect("valid web source");
        assert!(web.categories.iter().any(|label| label == "非蓝奏云源"));
        assert_eq!(web.url, "https://example.com/page");

        // Composite root aggregating one Lanzou and one web member.
        let mut composite = source("混合合集", 1);
        let mut lanzou = member("l", "", 1);
        lanzou.url = "https://www.lanzoux.com/b00xyz".to_owned();
        let mut page = member("w", "", 1);
        page.url = "https://example.org/a".to_owned();
        composite.members = vec![lanzou, page];
        validate_stored_source(&mut composite).expect("valid composite");
        assert!(composite.categories.iter().any(|label| label == "蓝奏云源"));
        assert!(composite
            .categories
            .iter()
            .any(|label| label == "非蓝奏云源"));
    }

    #[test]
    fn cycles_bad_parents_and_non_web_schemes_are_rejected() {
        let mut cycle = source("cycle", 1);
        let mut a = member("a", "b", 3);
        a.title = "A".to_owned();
        let mut b = member("b", "a", 3);
        b.title = "B".to_owned();
        cycle.members = vec![a, b];
        assert!(validate_stored_source(&mut cycle).is_err());

        let mut bad_parent = source("bad", 1);
        let mut file = member("f", "missing", 1);
        file.url = "https://www.lanzoux.com/b1".to_owned();
        bad_parent.members = vec![file];
        assert!(validate_stored_source(&mut bad_parent).is_err());

        // Ordinary HTTP is a valid web source in the shared v2 protocol.
        let mut http_member = source("h", 1);
        let mut plain = member("p", "", 1);
        plain.url = "http://example.com/a".to_owned();
        http_member.members = vec![plain];
        validate_stored_source(&mut http_member).expect("HTTP web member is allowed");
        assert_eq!(http_member.members[0].url, "http://example.com/a");
        assert!(http_member.members[0]
            .categories
            .iter()
            .any(|label| label == "非蓝奏云源"));
        http_member.members[0].url = "file:///private/a".to_owned();
        assert!(validate_stored_source(&mut http_member).is_err());
    }

    #[test]
    fn depth_over_the_server_ceiling_is_rejected() {
        let chain = |count: usize| {
            let mut root = source("deep", 1);
            let mut nodes = Vec::new();
            for index in 0..count {
                let parent = if index == 0 {
                    String::new()
                } else {
                    format!("n{}", index - 1)
                };
                let mut folder = member(&format!("n{index}"), &parent, 3);
                folder.title = format!("L{index}");
                nodes.push(folder);
            }
            root.members = nodes;
            root
        };
        let mut ok = chain(MAX_MEMBER_DEPTH);
        validate_stored_source(&mut ok).expect("depth 32 accepted");
        let mut too_deep = chain(MAX_MEMBER_DEPTH + 1);
        assert!(validate_stored_source(&mut too_deep).is_err());
    }

    #[test]
    fn duplicate_root_ids_and_bad_documents_are_rejected() {
        let dup = doc(
            r#"{"v":2,"id":"same","kind":3,"url":"https://example.com/a"},
            {"v":2,"id":"same","kind":3,"url":"https://example.com/b"}"#,
        );
        assert!(validate_market_source_bytes(&dup).is_err());

        assert!(validate_market_source_bytes(b"not json").is_err());
        assert!(validate_market_source_bytes(br#"{"version":1,"sources":[]}"#).is_err());
        assert!(validate_market_source_bytes(
            br#"{"version":2,"sources":[{"v":2,"id":"a","kind":9}]}"#
        )
        .is_err());
        assert!(validate_market_source_bytes(br#"{"version":2,"sources":[{"v":2,"id":"a","kind":4,"members":[{"id":"m","kind":1,"url":"https://www.lanzoux.com/b1"}]}]}"#).is_err());
    }

    #[test]
    fn nfkc_category_labels_match_the_java_normalizer() {
        let text = doc(
            r#"{"v":2,"id":"a","kind":3,"url":"https://example.com/x","categories":["ＡＩ"," 工具 "]}"#,
        );
        // Validated document folds full-width forms and trims.
        let mut web = source("a", 3);
        web.url = "https://example.com/x".to_owned();
        web.categories = vec!["ＡＩ".to_owned(), " 工具 ".to_owned()];
        validate_stored_source(&mut web).expect("valid");
        assert!(web.categories.iter().any(|label| label == "AI"));
        assert!(web.categories.iter().any(|label| label == "工具"));
        assert!(validate_market_source_bytes(&text).is_ok());
    }

    #[test]
    fn market_bytes_keep_author_root_id_and_check_every_node() {
        // A document with one good and one broken source fails as a whole,
        // without skipping the broken node.
        let mixed = doc(
            r#"{"v":2,"id":"好-源","kind":3,"url":"https://example.com/ok"},
            {"v":2,"id":"坏","kind":1,"members":[{"id":"m","parent":"ghost","kind":1,"url":"https://www.lanzoux.com/b1"}]}"#,
        );
        assert!(validate_market_source_bytes(&mixed).is_err());

        let ok = doc(r#"{"v":2,"id":"好-源","kind":3,"title":"","url":"https://example.com/ok"}"#);
        assert!(validate_market_source_bytes(&ok).is_ok());
    }

    #[test]
    fn root_url_accepts_web_schemes_and_is_bounded() {
        let mut web = source("web", 3);
        web.url = "http://example.com/a".to_owned();
        validate_stored_source(&mut web).expect("HTTP web root is allowed");
        assert_eq!(web.url, "http://example.com/a");
        web.url = "file:///private/a".to_owned();
        assert!(validate_stored_source(&mut web).is_err());

        // The address ceiling is the protocol's 1024 chars, not a guess.
        let mut too_long = source("long", 3);
        too_long.url = format!("https://example.com/{}", "a".repeat(MAX_URL_CHARS));
        assert!(validate_stored_source(&mut too_long).is_err());

        let mut fits = source("fits", 3);
        fits.url = format!("https://example.com/{}", "a".repeat(MAX_URL_CHARS - 20));
        validate_stored_source(&mut fits).expect("within the URL ceiling");

        // A stable root id is not required to look like a URL or carry local:.
        assert_eq!(fits.id, "fits");
    }
}
