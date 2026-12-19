//! Standard LZPMarket repository ZIP, the container the project publisher writes
//! and the importer reads.
//!
//! Layout, from `docs/lzpmarket-protocol.md`: the archive root holds
//! `lzpmarket.json`, `sources.lzp`, `README.md` and an optional `assets/` tree.
//! There is no outer directory and no development cache, and `sources.lzp` is
//! always the `LZP1` encapsulation of the plaintext source JSON, never the plain
//! document itself.
//!
//! The metadata travels as an already-parsed [`serde_json::Value`]: the single
//! `RepositoryMetadata` type lives in the repository client, so this layer stays
//! a pure packer/reader and never defines a second metadata struct.
//!
//! Only this crate's existing `zip = "4.6"` (deflate) and `lzpmarket_protocol`
//! are used, so packaging adds no dependency.

use std::{
    collections::HashSet,
    io::{Cursor, Read, Seek, Write},
};

use serde_json::Value;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

use crate::{
    error::{CoreError, CoreResult},
    lzpmarket_protocol as codec,
};

/// The fixed metadata file name at the archive root.
pub(crate) const METADATA_FILE: &str = "lzpmarket.json";
/// The fixed encapsulated source file name; repository publication always uses
/// this name.
pub(crate) const SOURCES_FILE: &str = "sources.lzp";
/// The default README path.
pub(crate) const README_FILE: &str = "README.md";
/// Asset directory prefix.
pub(crate) const ASSETS_PREFIX: &str = "assets/";

/// Bounded `lzpmarket.json` size.
pub(crate) const MAX_METADATA_BYTES: usize = 512 * 1024;
/// Bounded README size.
pub(crate) const MAX_README_BYTES: usize = 2 * 1024 * 1024;
/// Bounded single asset size.
pub(crate) const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
/// Bounded combined asset size.
pub(crate) const MAX_ASSETS_BYTES: usize = 64 * 1024 * 1024;
/// Bounded archive size, so a hostile file cannot be read into memory whole.
pub(crate) const MAX_ARCHIVE_BYTES: usize = 96 * 1024 * 1024;
/// Bounded entry count.
pub(crate) const MAX_ENTRIES: usize = 4096;
/// Bounded README/source path length.
const MAX_PATH_CHARS: usize = 512;

/// One asset to pack, addressed by its archive-relative `assets/...` path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarketAsset {
    pub path: String,
    pub bytes: Vec<u8>,
}

/// Everything a standard repository archive carries, in decoded form. The
/// importer turns this into the client's own types; `sources` is the plaintext
/// source JSON that the `LZP1` layer already unwrapped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarketPackageParts {
    pub metadata: Value,
    pub sources: Vec<u8>,
    pub readme: Vec<u8>,
    pub assets: Vec<MarketAsset>,
}

/// Builds a standard repository archive from an explicit metadata document, the
/// plaintext source JSON, the README bytes and the asset set.
///
/// The source document is sealed with a fresh random IV through the shared
/// `LZP1` codec, and every file is stored with maximum Deflate compression. The
/// `readme`/`sources` keys of the written metadata are pinned to the exact names
/// stored, so the archive is self-consistent even when the caller left them out.
pub(crate) fn build_market_package(
    metadata: &Value,
    sources: &[u8],
    readme: &[u8],
    assets: &[MarketAsset],
) -> CoreResult<Vec<u8>> {
    let object = metadata
        .as_object()
        .ok_or_else(|| CoreError::invalid("仓库元数据必须是 JSON 对象"))?;
    // The archive layout is fixed: the README is `README.md` and the sealed
    // source is `sources.lzp`, so a declaration that names anything else is
    // rejected instead of producing a package the reader would refuse.
    declared_readme(object)?;
    declared_sources(object)?;
    if readme.len() > MAX_README_BYTES {
        return Err(package_error("package_too_large", "README 超过允许的大小"));
    }
    if sources.len() > codec::MAX_SOURCE_BYTES {
        return Err(CoreError::new(
            "lzp_source_too_large",
            "源文档超过 8 MiB 上限",
            false,
        ));
    }

    let mut seen_assets: HashSet<&str> = HashSet::new();
    let mut asset_total = 0usize;
    for asset in assets {
        validate_asset_path(&asset.path)?;
        if !seen_assets.insert(asset.path.as_str()) {
            return Err(package_error(
                "package_duplicate_entry",
                "仓库包含重复的资源条目",
            ));
        }
        if asset.bytes.len() > MAX_ASSET_BYTES {
            return Err(package_error(
                "package_too_large",
                "单个图片资源超过允许的大小",
            ));
        }
        asset_total += asset.bytes.len();
        if asset_total > MAX_ASSETS_BYTES {
            return Err(package_error(
                "package_too_large",
                "图片资源总量超过允许的大小",
            ));
        }
    }

    // Keep the archive self-consistent without inventing fields: only the two
    // path keys are pinned to what is actually written.
    let mut normalized = object.clone();
    normalized.insert("readme".to_owned(), Value::String(README_FILE.to_owned()));
    normalized.insert("sources".to_owned(), Value::String(SOURCES_FILE.to_owned()));
    let metadata_bytes = serde_json::to_vec(&Value::Object(normalized))
        .map_err(|_| CoreError::invalid("仓库元数据无法序列化"))?;
    if metadata_bytes.len() > MAX_METADATA_BYTES {
        return Err(package_error(
            "package_too_large",
            "lzpmarket.json 超过允许的大小",
        ));
    }

    let sealed = codec::encode(sources)?;

    // `ZipWriter` needs `Write + Seek`, so the sink is a `Cursor` over a `Vec`
    // and the finished bytes come back out of it.
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(9));
    write_entry(&mut writer, METADATA_FILE, &metadata_bytes, options)?;
    write_entry(&mut writer, SOURCES_FILE, &sealed, options)?;
    write_entry(&mut writer, README_FILE, readme, options)?;
    for asset in assets {
        write_entry(&mut writer, &asset.path, &asset.bytes, options)?;
    }
    let cursor = writer
        .finish()
        .map_err(|error| CoreError::io(format!("完成仓库 ZIP 失败: {error}")))?;
    Ok(cursor.into_inner())
}

/// Reads a standard repository archive back into decoded parts, ready for the
/// importer.
///
/// Every entry name is validated before use: no absolute path, no backslash, no
/// empty/`.`/`..` segment, no NUL, and no top-level name outside `lzpmarket.json`
/// / the declared README / `sources.lzp` / `assets/**`. The source file must be a
/// real `LZP1` container, so a plaintext `sources.json` dropped into the archive
/// is rejected instead of being silently accepted.
pub(crate) fn read_market_package(bytes: &[u8]) -> CoreResult<MarketPackageParts> {
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(package_error(
            "package_too_large",
            "仓库 ZIP 超过允许的大小",
        ));
    }
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| package_error("package_bad_archive", "仓库 ZIP 无法读取"))?;
    if archive.is_empty() || archive.len() > MAX_ENTRIES {
        return Err(package_error(
            "package_bad_archive",
            "仓库 ZIP 条目数量不可用",
        ));
    }

    let mut metadata_bytes: Option<Vec<u8>> = None;
    let mut sealed_sources: Option<Vec<u8>> = None;
    let mut readme_bytes: Option<Vec<u8>> = None;
    let mut assets: Vec<MarketAsset> = Vec::new();
    let mut asset_total = 0usize;
    let mut seen: HashSet<String> = HashSet::new();

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|_| package_error("package_bad_archive", "仓库 ZIP 条目无法读取"))?;
        let name = entry.name().to_owned();
        if entry.is_dir() {
            // The only directory the layout allows is the assets container.
            if name != ASSETS_PREFIX {
                return Err(package_error(
                    "package_bad_layout",
                    "仓库 ZIP 不允许外层目录",
                ));
            }
            continue;
        }
        if entry.enclosed_name().is_none() {
            return Err(package_error("package_bad_path", "仓库 ZIP 条目路径越界"));
        }
        let name = normalize_entry_name(&name)?;
        if !seen.insert(name.clone()) {
            return Err(package_error(
                "package_duplicate_entry",
                "仓库 ZIP 包含重复条目",
            ));
        }
        // The README is a root file: a name inside `assets/` is an asset, never
        // the archive README.
        let is_readme = !name.contains('/') && name.eq_ignore_ascii_case(README_FILE);

        match name.as_str() {
            METADATA_FILE => {
                metadata_bytes = Some(read_bounded(&mut entry, MAX_METADATA_BYTES)?);
            }
            SOURCES_FILE => {
                sealed_sources = Some(read_bounded(&mut entry, codec::MAX_ENCRYPTED_BYTES)?);
            }
            _ if is_readme => {
                readme_bytes = Some(read_bounded(&mut entry, MAX_README_BYTES)?);
            }
            _ if name.starts_with(ASSETS_PREFIX) => {
                let asset_bytes = read_bounded(&mut entry, MAX_ASSET_BYTES)?;
                asset_total += asset_bytes.len();
                if asset_total > MAX_ASSETS_BYTES {
                    return Err(package_error(
                        "package_too_large",
                        "图片资源总量超过允许的大小",
                    ));
                }
                assets.push(MarketAsset {
                    path: name,
                    bytes: asset_bytes,
                });
            }
            _ => {
                return Err(package_error(
                    "package_bad_layout",
                    "仓库 ZIP 根目录包含未允许的文件",
                ));
            }
        }
    }

    let metadata_bytes = metadata_bytes
        .ok_or_else(|| package_error("package_missing_file", "仓库缺少 lzpmarket.json"))?;
    let sealed_sources = sealed_sources
        .ok_or_else(|| package_error("package_missing_file", "仓库缺少 sources.lzp"))?;
    let readme = readme_bytes
        .ok_or_else(|| package_error("package_missing_file", "仓库根目录缺少 README.md"))?;
    let metadata: Value = serde_json::from_slice(&metadata_bytes)
        .map_err(|_| package_error("package_bad_metadata", "lzpmarket.json 不是合法 JSON"))?;
    let object = metadata
        .as_object()
        .ok_or_else(|| package_error("package_bad_metadata", "lzpmarket.json 不是 JSON 对象"))?;
    // The declarations must match the files that were actually present, so a
    // metadata document that points at a missing or renamed entry is rejected
    // instead of being accepted as though the layout were consistent.
    if declared_readme(object).is_err() || declared_sources(object).is_err() {
        return Err(package_error(
            "package_bad_metadata",
            "lzpmarket.json 的 readme/sources 与实际文件不一致",
        ));
    }
    let sources = codec::decode(&sealed_sources)?;

    Ok(MarketPackageParts {
        metadata,
        sources,
        readme,
        assets,
    })
}

fn write_entry<W: Write + Seek>(
    writer: &mut ZipWriter<W>,
    name: &str,
    bytes: &[u8],
    options: SimpleFileOptions,
) -> CoreResult<()> {
    writer
        .start_file(name.to_owned(), options)
        .map_err(|error| CoreError::io(format!("创建仓库 ZIP 条目失败: {error}")))?;
    writer
        .write_all(bytes)
        .map_err(|error| CoreError::io(format!("写入仓库 ZIP 条目失败: {error}")))
}

fn read_bounded<R: Read>(reader: &mut R, max_bytes: usize) -> CoreResult<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut output)
        .map_err(|error| CoreError::io(format!("读取仓库 ZIP 条目失败: {error}")))?;
    if output.len() > max_bytes {
        return Err(package_error(
            "package_too_large",
            "仓库 ZIP 条目超过允许的大小",
        ));
    }
    Ok(output)
}

/// Requires a root-relative file name: no leading slash, no backslash or NUL, no
/// control character, and never an empty/`.`/`..` segment.
fn normalize_entry_name(name: &str) -> CoreResult<String> {
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
        || name.chars().any(char::is_control)
        || name.chars().count() > MAX_PATH_CHARS
    {
        return Err(package_error("package_bad_path", "仓库 ZIP 条目路径不可用"));
    }
    let segments: Vec<&str> = name.split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return Err(package_error("package_bad_path", "仓库 ZIP 条目路径越界"));
    }
    Ok(segments.join("/"))
}

/// A packable asset path: `assets/<file>` with a safe name, never the bare
/// directory entry.
fn validate_asset_path(path: &str) -> CoreResult<()> {
    let normalized = normalize_entry_name(path)?;
    let rest = normalized
        .strip_prefix(ASSETS_PREFIX)
        .ok_or_else(|| CoreError::invalid("图片资源路径必须以 assets/ 开头"))?;
    if rest.is_empty() || rest.ends_with('/') {
        return Err(CoreError::invalid("图片资源路径必须是文件"));
    }
    Ok(())
}

/// The metadata `readme` value: absent or blank means the standard `README.md`;
/// any other present value must name exactly the standard root file, so build
/// and read always agree.
fn declared_readme(object: &serde_json::Map<String, Value>) -> CoreResult<&'static str> {
    // `README.md` and `readme.md` are the same root file on every platform the
    // client runs on and the service accepts both spellings.
    check_declared_path(object, "readme", README_FILE, true)
}

/// The metadata `sources` value: absent or blank means `sources.lzp`; any other
/// present value must be the standard sealed source name.
fn declared_sources(object: &serde_json::Map<String, Value>) -> CoreResult<&'static str> {
    check_declared_path(object, "sources", SOURCES_FILE, false)
}

/// Both path keys are part of the fixed layout, so a declaration either matches
/// the file that is actually written or the build is refused.
fn check_declared_path(
    object: &serde_json::Map<String, Value>,
    key: &'static str,
    expected: &'static str,
    ignore_ascii_case: bool,
) -> CoreResult<&'static str> {
    let raw = match object.get(key) {
        None | Some(Value::Null) => return Ok(expected),
        Some(Value::String(value)) => value.trim(),
        Some(_) => return Err(CoreError::invalid(format!("仓库元数据 {key} 必须是字符串"))),
    };
    if raw.is_empty() {
        return Ok(expected);
    }
    let normalized = normalize_entry_name(raw)?;
    let matched = if ignore_ascii_case {
        normalized.eq_ignore_ascii_case(expected)
    } else {
        normalized == expected
    };
    if !matched {
        return Err(CoreError::invalid(format!(
            "仓库发布 {key} 必须命名为 {expected}"
        )));
    }
    Ok(expected)
}

fn package_error(code: &'static str, message: &'static str) -> CoreError {
    CoreError::new(code, message, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SOURCE: &str = r#"{"version":2,"sources":[{"v":2,"id":"local:demo","kind":1,"title":"工具","url":"","categories":["蓝奏云源"],"members":[]}]}"#;

    fn metadata() -> Value {
        json!({
            "schema": 1,
            "name": "lzpmarket-demo",
            "version": "1.0.0",
            "versionMode": "semantic",
            "publisher": "LanzouPlus",
        })
    }

    fn entry_names(archive: &[u8]) -> Vec<String> {
        let mut archive = ZipArchive::new(Cursor::new(archive.to_vec())).expect("zip");
        let mut names = Vec::new();
        for index in 0..archive.len() {
            names.push(archive.by_index(index).expect("entry").name().to_owned());
        }
        names.sort();
        names
    }

    #[test]
    fn test_package_round_trips_every_part() {
        let assets = vec![MarketAsset {
            path: "assets/icon.webp".to_owned(),
            bytes: vec![1, 2, 3, 4],
        }];
        let archive = build_market_package(&metadata(), SOURCE.as_bytes(), b"# Demo\n", &assets)
            .expect("build");
        let parts = read_market_package(&archive).expect("read");
        assert_eq!(parts.sources.as_slice(), SOURCE.as_bytes());
        assert_eq!(parts.readme.as_slice(), b"# Demo\n".as_slice());
        assert_eq!(parts.assets, assets);
        assert_eq!(parts.metadata["schema"], 1);
        // The path keys are pinned to the names actually written.
        assert_eq!(parts.metadata["sources"], SOURCES_FILE);
        assert_eq!(parts.metadata["readme"], README_FILE);
    }

    #[test]
    fn test_package_has_no_outer_directory_and_only_the_standard_layout() {
        let archive =
            build_market_package(&metadata(), SOURCE.as_bytes(), b"readme", &[]).expect("build");
        assert_eq!(
            entry_names(&archive),
            vec![README_FILE, METADATA_FILE, SOURCES_FILE]
        );
    }

    #[test]
    fn test_sealed_source_is_not_plaintext_and_is_a_real_container() {
        let archive =
            build_market_package(&metadata(), SOURCE.as_bytes(), b"readme", &[]).expect("build");
        let mut zip = ZipArchive::new(Cursor::new(archive.clone())).expect("zip");
        let mut sealed = Vec::new();
        zip.by_name(SOURCES_FILE)
            .expect("sources.lzp")
            .read_to_end(&mut sealed)
            .expect("read");
        assert_eq!(&sealed[..4], b"LZP1".as_slice());
        assert_ne!(sealed.as_slice(), SOURCE.as_bytes());
        assert_eq!(codec::decode(&sealed).expect("decode"), SOURCE.as_bytes());
        // Reading the archive returns the plaintext, not the sealed bytes.
        assert_eq!(
            read_market_package(&archive).expect("read").sources,
            SOURCE.as_bytes()
        );
    }

    #[test]
    fn test_plain_sources_json_is_rejected() {
        let archive =
            build_market_package(&metadata(), SOURCE.as_bytes(), b"readme", &[]).expect("build");
        let tampered = rewrite_archive(&archive, SOURCES_FILE, SOURCE.as_bytes());
        assert_eq!(
            read_market_package(&tampered)
                .expect_err("plaintext source")
                .code,
            "lzp_bad_magic"
        );
    }

    #[test]
    fn test_traversal_and_unknown_root_files_are_rejected() {
        for (hostile, expected) in [
            ("../evil.txt", "package_bad_path"),
            ("assets/../../evil.txt", "package_bad_path"),
            ("sub/README.md", "package_bad_layout"),
            ("extra.json", "package_bad_layout"),
            ("C:/evil.txt", "package_bad_path"),
        ] {
            let archive = build_market_package(&metadata(), SOURCE.as_bytes(), b"readme", &[])
                .expect("build");
            let tampered = append_entry(&archive, hostile, b"x");
            assert_eq!(
                read_market_package(&tampered).expect_err(hostile).code,
                expected,
                "{hostile}"
            );
        }
        // A traversal-shaped asset path fails the packer before any write.
        let bad = vec![MarketAsset {
            path: "assets/../evil.webp".to_owned(),
            bytes: vec![0],
        }];
        assert_eq!(
            build_market_package(&metadata(), SOURCE.as_bytes(), b"readme", &bad)
                .expect_err("asset traversal")
                .code,
            "package_bad_path"
        );
    }

    #[test]
    fn test_missing_or_wrong_layout_parts_are_rejected() {
        let archive =
            build_market_package(&metadata(), SOURCE.as_bytes(), b"readme", &[]).expect("build");
        assert_eq!(
            read_market_package(&rewrite_archive(&archive, METADATA_FILE, b"not json"))
                .expect_err("metadata")
                .code,
            "package_bad_metadata"
        );
        let without_readme = drop_entry(&archive, README_FILE);
        assert_eq!(
            read_market_package(&without_readme)
                .expect_err("readme")
                .code,
            "package_missing_file"
        );
        assert_eq!(
            read_market_package(b"not a zip").expect_err("zip").code,
            "package_bad_archive"
        );
    }

    #[test]
    fn test_source_path_key_must_stay_sources_lzp() {
        let mut value = metadata();
        value["sources"] = Value::String("sources.json".to_owned());
        assert_eq!(
            build_market_package(&value, SOURCE.as_bytes(), b"readme", &[])
                .expect_err("sources name")
                .code,
            "invalid_argument"
        );
    }

    #[test]
    fn test_readme_and_sources_must_name_the_standard_files() {
        let mut value = metadata();
        value["readme"] = Value::String("../README.md".to_owned());
        assert_eq!(
            build_market_package(&value, SOURCE.as_bytes(), b"readme", &[])
                .expect_err("readme traversal")
                .code,
            "package_bad_path"
        );
        let mut value = metadata();
        value["readme"] = Value::String("docs/README.md".to_owned());
        assert_eq!(
            build_market_package(&value, SOURCE.as_bytes(), b"readme", &[])
                .expect_err("nested readme")
                .code,
            "invalid_argument"
        );
        let mut value = metadata();
        value["readme"] = Value::String("Intro.md".to_owned());
        assert_eq!(
            build_market_package(&value, SOURCE.as_bytes(), b"readme", &[])
                .expect_err("renamed readme")
                .code,
            "invalid_argument"
        );
        // A blank declaration is the documented default and still builds.
        let mut value = metadata();
        value["readme"] = Value::String(String::new());
        value["sources"] = Value::String(String::new());
        build_market_package(&value, SOURCE.as_bytes(), b"readme", &[]).expect("blank defaults");
    }

    /// The reader must not accept a metadata document that points at a file the
    /// archive does not actually contain.
    #[test]
    fn test_reader_rejects_metadata_that_disagrees_with_the_files() {
        let archive =
            build_market_package(&metadata(), SOURCE.as_bytes(), b"readme", &[]).expect("build");
        for key in ["sources", "readme"] {
            let mut value = metadata();
            value[key] = Value::String("missing.name".to_owned());
            let declared = value.to_string().into_bytes();
            let tampered = rewrite_archive(&archive, METADATA_FILE, &declared);
            assert_eq!(
                read_market_package(&tampered).expect_err(key).code,
                "package_bad_metadata",
                "{key}"
            );
        }
        // A metadata body that is valid JSON but not an object is rejected too.
        let tampered = rewrite_archive(&archive, METADATA_FILE, b"[]");
        assert_eq!(
            read_market_package(&tampered).expect_err("array").code,
            "package_bad_metadata"
        );
    }

    /// Rebuilds an archive with one entry's bytes replaced, so a reader test can
    /// prove the reader rejects a hostile archive rather than the writer.
    fn rewrite_archive(archive: &[u8], target: &str, replacement: &[u8]) -> Vec<u8> {
        let mut zip = ZipArchive::new(Cursor::new(archive.to_vec())).expect("zip");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9));
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).expect("entry");
            let name = entry.name().to_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("read");
            if name == target {
                bytes = replacement.to_vec();
            }
            writer.start_file(name, options).expect("start");
            writer.write_all(&bytes).expect("write");
        }
        writer.finish().expect("finish").into_inner()
    }

    /// Rebuilds an archive with one extra entry appended.
    fn append_entry(archive: &[u8], name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut zip = ZipArchive::new(Cursor::new(archive.to_vec())).expect("zip");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9));
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).expect("entry");
            let entry_name = entry.name().to_owned();
            let mut entry_bytes = Vec::new();
            entry.read_to_end(&mut entry_bytes).expect("read");
            writer.start_file(entry_name, options).expect("start");
            writer.write_all(&entry_bytes).expect("write");
        }
        writer
            .start_file(name.to_owned(), options)
            .expect("start extra");
        writer.write_all(bytes).expect("write extra");
        writer.finish().expect("finish").into_inner()
    }

    /// Rebuilds an archive without one entry.
    fn drop_entry(archive: &[u8], name: &str) -> Vec<u8> {
        let mut zip = ZipArchive::new(Cursor::new(archive.to_vec())).expect("zip");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9));
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).expect("entry");
            let entry_name = entry.name().to_owned();
            if entry_name == name {
                continue;
            }
            let mut entry_bytes = Vec::new();
            entry.read_to_end(&mut entry_bytes).expect("read");
            writer.start_file(entry_name, options).expect("start");
            writer.write_all(&entry_bytes).expect("write");
        }
        writer.finish().expect("finish").into_inner()
    }
}
