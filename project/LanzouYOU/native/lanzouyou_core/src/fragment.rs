use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

use crate::{
    error::{CoreError, CoreResult},
    validation,
};

const DESCRIPTION_PREFIX: &str = "lanzouyou-part:v1:";
const PART_PREFIX: &str = "part:";
const PROTOCOL_VERSION: u8 = 1;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FragmentMode {
    ByteSplit,
    ArchiveVolume,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(
    tag = "strategy",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum FragmentSplitPolicy {
    Automatic,
    Parts { part_count: usize },
    PartBytes { part_bytes: u64 },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmedUploadLimit {
    pub bytes: u64,
    pub label: String,
    pub value: String,
    pub source: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FragmentUploadPlan {
    pub mode: FragmentMode,
    pub split: FragmentSplitPolicy,
    pub original_bytes: u64,
    pub split_bytes: u64,
    pub part_count: usize,
    pub part_bytes: u64,
    pub account_limit: Option<ConfirmedUploadLimit>,
    pub decision: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveInputKind {
    Plain,
    Zip,
    SevenZip,
}

impl ArchiveInputKind {
    fn is_archive(self) -> bool {
        !matches!(self, Self::Plain)
    }

    fn rebuilt_file_name(self) -> &'static str {
        match self {
            Self::Plain | Self::Zip => "volume-source.zip",
            Self::SevenZip => "volume-source.7z",
        }
    }
}

impl FragmentMode {
    fn code(self) -> &'static str {
        match self {
            Self::ByteSplit => "b",
            Self::ArchiveVolume => "z",
        }
    }

    fn from_code(value: &str) -> CoreResult<Self> {
        match value {
            "b" | "byte_split" => Ok(Self::ByteSplit),
            "z" | "archive_volume" => Ok(Self::ArchiveVolume),
            _ => Err(CoreError::invalid("part 分片模式无效")),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ByteSplit => "byte_split",
            Self::ArchiveVolume => "archive_volume",
        }
    }
}

pub(crate) fn plan_fragment_upload(
    source: &Path,
    mode: FragmentMode,
    split: &FragmentSplitPolicy,
    account_limit: Option<&ConfirmedUploadLimit>,
) -> CoreResult<FragmentUploadPlan> {
    if !source.is_file() {
        return Err(CoreError::invalid("分片上传源必须是普通文件"));
    }
    let original_name = source
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| CoreError::invalid("源文件名必须是 UTF-8"))?;
    validation::safe_filename(original_name)?;
    let original_bytes = fs::metadata(source).map_err(CoreError::io)?.len();
    if original_bytes == 0 {
        return Err(CoreError::invalid("空文件不能执行分片上传"));
    }
    let split_bytes = measured_split_bytes(source, mode)?;
    let (part_count, part_bytes, decision) = match split {
        FragmentSplitPolicy::Automatic => {
            let limit = account_limit.ok_or_else(|| {
                CoreError::new(
                    "upload_limit_unknown",
                    "账号未提供可确认的单文件上传上限，自动分片不会猜测该限制",
                    false,
                )
                .with_details(serde_json::json!({
                    "fact": "singleFileLimit",
                    "manualStrategies": ["parts", "part_bytes"]
                }))
            })?;
            if limit.bytes == 0 {
                return Err(CoreError::new(
                    "upload_limit_invalid",
                    "账号报告的单个文件上传上限无效",
                    false,
                ));
            }
            let count = count_for_max_bytes(split_bytes, limit.bytes)?;
            (
                count,
                split_bytes.div_ceil(count as u64),
                "confirmed_account_limit",
            )
        }
        FragmentSplitPolicy::Parts { part_count } => {
            validate_plan_count(split_bytes, *part_count)?;
            (
                *part_count,
                split_bytes.div_ceil(*part_count as u64),
                "manual_part_count",
            )
        }
        FragmentSplitPolicy::PartBytes { part_bytes } => {
            if *part_bytes == 0 {
                return Err(CoreError::invalid("单卷字节数必须大于 0"));
            }
            let count = count_for_max_bytes(split_bytes, *part_bytes)?;
            (
                count,
                split_bytes.div_ceil(count as u64),
                "manual_part_bytes",
            )
        }
    };
    if let Some(limit) = account_limit {
        if part_bytes > limit.bytes {
            return Err(CoreError::new(
                "upload_limit_exceeded",
                "规划出的单片大小超过账号已确认的上传上限",
                false,
            )
            .with_details(serde_json::json!({
                "partBytes": part_bytes,
                "limitBytes": limit.bytes
            })));
        }
    }
    Ok(FragmentUploadPlan {
        mode,
        split: split.clone(),
        original_bytes,
        split_bytes,
        part_count,
        part_bytes,
        account_limit: account_limit.cloned(),
        decision,
    })
}

pub(crate) fn confirmed_single_file_limit(
    capabilities: &Value,
) -> CoreResult<ConfirmedUploadLimit> {
    let fact = capabilities
        .get("facts")
        .and_then(Value::as_array)
        .and_then(|facts| {
            facts
                .iter()
                .find(|fact| fact.get("id").and_then(Value::as_str) == Some("singleFileLimit"))
        })
        .ok_or_else(upload_limit_unknown)?;
    if fact.get("known").and_then(Value::as_bool) != Some(true) {
        return Err(upload_limit_unknown());
    }
    let value = fact
        .get("value")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(upload_limit_unknown)?;
    let bytes = parse_display_bytes(value).ok_or_else(upload_limit_unknown)?;
    let label = fact
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("单个文件大小")
        .to_owned();
    Ok(ConfirmedUploadLimit {
        bytes,
        label,
        value: value.to_owned(),
        source: "account_capabilities.singleFileLimit".to_owned(),
    })
}

fn upload_limit_unknown() -> CoreError {
    CoreError::new(
        "upload_limit_unknown",
        "账号未提供可确认的单文件上传上限，自动分片不会猜测该限制",
        false,
    )
}

fn measured_split_bytes(source: &Path, mode: FragmentMode) -> CoreResult<u64> {
    match mode {
        FragmentMode::ByteSplit => fs::metadata(source).map_err(CoreError::io).map(|m| m.len()),
        FragmentMode::ArchiveVolume => {
            let root = create_temp_root()?;
            let measured = (|| {
                let kind = archive_input_kind(source)?;
                let archive = root.join(kind.rebuilt_file_name());
                build_volume_archive(source, &archive, kind, &root)?;
                fs::metadata(archive)
                    .map_err(CoreError::io)
                    .map(|m| m.len())
            })();
            let _ = fs::remove_dir_all(&root);
            measured
        }
    }
}

fn count_for_max_bytes(bytes: u64, max_part_bytes: u64) -> CoreResult<usize> {
    if max_part_bytes == 0 {
        return Err(CoreError::invalid("单卷字节数必须大于 0"));
    }
    let raw = bytes.div_ceil(max_part_bytes).max(2);
    let count =
        usize::try_from(raw).map_err(|_| CoreError::invalid("分片数量超出本机可处理范围"))?;
    validate_plan_count(bytes, count)?;
    Ok(count)
}

fn validate_plan_count(bytes: u64, part_count: usize) -> CoreResult<()> {
    if part_count < 2 {
        return Err(CoreError::invalid("分片数量必须至少为 2"));
    }
    if u64::try_from(part_count).map_or(true, |count| count > bytes) {
        return Err(CoreError::invalid("分片数量不能超过待分片数据字节数"));
    }
    Ok(())
}

fn parse_display_bytes(value: &str) -> Option<u64> {
    let compact = value.trim().replace(' ', "").to_ascii_uppercase();
    let split = compact
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(compact.len());
    let number = compact.get(..split)?.parse::<f64>().ok()?;
    if !number.is_finite() || number <= 0.0 {
        return None;
    }
    let unit = compact.get(split..)?;
    let multiplier = match unit {
        "B" | "字节" => 1_f64,
        "K" | "KB" => 1_000_f64,
        "KI" | "KIB" => 1_024_f64,
        "M" | "MB" => 1_000_000_f64,
        "MI" | "MIB" => 1_048_576_f64,
        "G" | "GB" => 1_000_000_000_f64,
        "GI" | "GIB" => 1_073_741_824_f64,
        "T" | "TB" => 1_000_000_000_000_f64,
        "TI" | "TIB" => 1_099_511_627_776_f64,
        _ => return None,
    };
    let bytes = number * multiplier;
    if bytes > u64::MAX as f64 {
        None
    } else {
        Some(bytes.floor() as u64)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FragmentManifest {
    pub version: u8,
    pub mode: FragmentMode,
    pub original_name: String,
    pub original_bytes: u64,
    pub part_count: usize,
    pub binary_width: usize,
    pub archive_input: bool,
}

impl FragmentManifest {
    pub(crate) fn new(
        mode: FragmentMode,
        original_name: String,
        original_bytes: u64,
        part_count: usize,
        archive_input: bool,
    ) -> CoreResult<Self> {
        validation::safe_filename(&original_name)?;
        if part_count < 2 {
            return Err(CoreError::invalid("分片数量必须至少为 2"));
        }
        if original_bytes == 0 {
            return Err(CoreError::invalid("空文件不能执行分片上传"));
        }
        let binary_width = binary_width(part_count);
        Ok(Self {
            version: PROTOCOL_VERSION,
            mode,
            original_name,
            original_bytes,
            part_count,
            binary_width,
            archive_input,
        })
    }

    pub(crate) fn description_marker(&self) -> CoreResult<String> {
        let json = serde_json::to_vec(self)
            .map_err(|_| CoreError::new("internal_error", "分片描述序列化失败", false))?;
        Ok(format!(
            "{DESCRIPTION_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(json)
        ))
    }

    pub(crate) fn parse_description(value: &str) -> CoreResult<Option<Self>> {
        let marker = value.lines().next().unwrap_or_default().trim();
        let Some(encoded) = marker.strip_prefix(DESCRIPTION_PREFIX) else {
            return Ok(None);
        };
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| CoreError::parse("分片目录标记损坏"))?;
        let manifest: Self =
            serde_json::from_slice(&bytes).map_err(|_| CoreError::parse("分片目录标记无效"))?;
        manifest.validate()?;
        Ok(Some(manifest))
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        if self.version != PROTOCOL_VERSION {
            return Err(CoreError::new(
                "unsupported_fragment_version",
                "该分片协议版本暂不受支持",
                false,
            ));
        }
        validation::safe_filename(&self.original_name)?;
        if self.original_bytes == 0 || self.part_count < 2 {
            return Err(CoreError::parse("分片清单参数无效"));
        }
        if self.binary_width != binary_width(self.part_count) {
            return Err(CoreError::parse("分片清单位宽不一致"));
        }
        Ok(())
    }

    pub(crate) fn binary_index(&self, index: usize) -> CoreResult<String> {
        if index == 0 || index > self.part_count {
            return Err(CoreError::invalid("分片序号超出范围"));
        }
        Ok(format!("{index:0width$b}", width = self.binary_width))
    }

    pub(crate) fn upload_file_name(&self, index: usize) -> CoreResult<String> {
        let bits = self.binary_index(index)?;
        let suffix = Path::new(&self.original_name)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("bin");
        Ok(format!("{bits}.{suffix}.apk"))
    }

    pub(crate) fn part_uri(&self, index: usize, share_url: &str) -> CoreResult<String> {
        let bits = self.binary_index(index)?;
        let total = format!("{:0width$b}", self.part_count, width = self.binary_width);
        let name = URL_SAFE_NO_PAD.encode(self.original_name.as_bytes());
        let archive_flag = if self.archive_input { "a" } else { "f" };
        Ok(format!(
            "{PART_PREFIX}v1:{}:{archive_flag}:{bits}:{total}:{}:{name}:{share_url}",
            self.mode.code(),
            self.original_bytes,
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FragmentPartLink {
    pub manifest: FragmentManifest,
    pub index: usize,
    pub share_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FragmentLinkSet {
    pub manifest: FragmentManifest,
    pub parts: Vec<FragmentPartLink>,
}

pub(crate) fn parse_part_links(text: &str) -> CoreResult<FragmentLinkSet> {
    let mut parsed = Vec::<FragmentPartLink>::new();
    let mut legacy_urls = Vec::<String>::new();

    for raw in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let Some(rest) = raw.strip_prefix(PART_PREFIX) else {
            return Err(CoreError::invalid("分片外链每一行都必须以 part: 开头"));
        };
        if rest.starts_with("v1:") {
            if !legacy_urls.is_empty() {
                return Err(CoreError::invalid("不能混用旧式与 v1 分片外链"));
            }
            parsed.push(parse_v1_part_uri(raw)?);
        } else {
            if !parsed.is_empty() {
                return Err(CoreError::invalid("不能混用旧式与 v1 分片外链"));
            }
            if rest.trim().is_empty() {
                return Err(CoreError::invalid("part: 后缺少分享地址"));
            }
            legacy_urls.push(rest.trim().to_owned());
        }
    }

    if parsed.is_empty() && legacy_urls.is_empty() {
        return Err(CoreError::invalid("没有检测到 part: 分片外链"));
    }

    if !legacy_urls.is_empty() {
        let count = legacy_urls.len();
        if count < 2 {
            return Err(CoreError::invalid("分片外链至少需要两片"));
        }
        let manifest = FragmentManifest::new(
            FragmentMode::ByteSplit,
            "lanzouyou-parts.bin".to_owned(),
            1,
            count,
            false,
        )?;
        let parts = legacy_urls
            .into_iter()
            .enumerate()
            .map(|(offset, share_url)| FragmentPartLink {
                manifest: manifest.clone(),
                index: offset + 1,
                share_url,
            })
            .collect();
        return Ok(FragmentLinkSet { manifest, parts });
    }

    let manifest = parsed[0].manifest.clone();
    manifest.validate()?;
    let mut slots = vec![false; manifest.part_count];
    for part in &parsed {
        if part.manifest != manifest {
            return Err(CoreError::invalid("分片外链来自不同文件或不同分片模式"));
        }
        let slot = part
            .index
            .checked_sub(1)
            .filter(|slot| *slot < slots.len())
            .ok_or_else(|| CoreError::invalid("分片序号超出范围"))?;
        if std::mem::replace(&mut slots[slot], true) {
            return Err(CoreError::invalid("分片外链包含重复片号"));
        }
    }
    if parsed.len() != manifest.part_count || slots.iter().any(|present| !present) {
        return Err(CoreError::invalid("分片外链不完整"));
    }
    parsed.sort_by_key(|part| part.index);
    Ok(FragmentLinkSet {
        manifest,
        parts: parsed,
    })
}

fn parse_v1_part_uri(raw: &str) -> CoreResult<FragmentPartLink> {
    let fields = raw.splitn(9, ':').collect::<Vec<_>>();
    if fields.len() != 9 || fields[0] != "part" || fields[1] != "v1" {
        return Err(CoreError::invalid("part:v1 分片外链格式无效"));
    }
    let mode = FragmentMode::from_code(fields[2])?;
    let archive_input = match fields[3] {
        "a" => true,
        "f" => false,
        _ => return Err(CoreError::invalid("part:v1 归档标记无效")),
    };
    let index = parse_binary(fields[4], "分片序号")?;
    let total = parse_binary(fields[5], "分片总数")?;
    if total < 2 || index == 0 || index > total {
        return Err(CoreError::invalid("part:v1 分片序号或总数无效"));
    }
    let original_bytes = fields[6]
        .parse::<u64>()
        .ok()
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| CoreError::invalid("part:v1 原文件大小无效"))?;
    let original_name = String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(fields[7])
            .map_err(|_| CoreError::invalid("part:v1 原文件名编码无效"))?,
    )
    .map_err(|_| CoreError::invalid("part:v1 原文件名不是 UTF-8"))?;
    let manifest =
        FragmentManifest::new(mode, original_name, original_bytes, total, archive_input)?;
    if fields[4].len() != manifest.binary_width || fields[5].len() != manifest.binary_width {
        return Err(CoreError::invalid("part:v1 二进制片号位宽无效"));
    }
    let share_url = fields[8].trim();
    if share_url.is_empty() {
        return Err(CoreError::invalid("part:v1 分享地址为空"));
    }
    Ok(FragmentPartLink {
        manifest,
        index,
        share_url: share_url.to_owned(),
    })
}

fn parse_binary(value: &str, label: &str) -> CoreResult<usize> {
    if value.is_empty() || value.bytes().any(|byte| byte != b'0' && byte != b'1') {
        return Err(CoreError::invalid(format!("{label}不是二进制")));
    }
    usize::from_str_radix(value, 2).map_err(|_| CoreError::invalid(format!("{label}过大")))
}

fn binary_width(total: usize) -> usize {
    let natural = usize::BITS as usize - total.leading_zeros() as usize;
    natural.max(4)
}

pub(crate) struct PreparedFragments {
    root: PathBuf,
    pub manifest: FragmentManifest,
    pub pieces: Vec<PathBuf>,
}

impl PreparedFragments {
    pub(crate) fn prepare(
        source: &Path,
        mode: FragmentMode,
        part_count: usize,
    ) -> CoreResult<Self> {
        if !source.is_file() {
            return Err(CoreError::invalid("分片上传源必须是普通文件"));
        }
        let metadata = fs::metadata(source).map_err(CoreError::io)?;
        let original_bytes = metadata.len();
        let original_name = source
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| CoreError::invalid("源文件名必须是 UTF-8"))?
            .to_owned();
        validation::safe_filename(&original_name)?;
        if original_bytes == 0 {
            return Err(CoreError::invalid("空文件不能执行分片上传"));
        }
        if u64::try_from(part_count).map_or(true, |count| count > original_bytes) {
            return Err(CoreError::invalid("分片数量不能超过源文件字节数"));
        }

        let root = create_temp_root()?;
        let prepared = (|| -> CoreResult<(FragmentManifest, Vec<PathBuf>)> {
            let (split_source, archive_input) = match mode {
                FragmentMode::ByteSplit => (source.to_path_buf(), false),
                FragmentMode::ArchiveVolume => {
                    let archive_kind = archive_input_kind(source)?;
                    let archive_path = root.join(archive_kind.rebuilt_file_name());
                    build_volume_archive(source, &archive_path, archive_kind, &root)?;
                    (archive_path, archive_kind.is_archive())
                }
            };
            let split_size = fs::metadata(&split_source).map_err(CoreError::io)?.len();
            if u64::try_from(part_count).map_or(true, |count| count > split_size) {
                return Err(CoreError::invalid(
                    "压缩后的数据不足以生成指定数量的非空分卷",
                ));
            }
            let manifest = FragmentManifest::new(
                mode,
                original_name,
                original_bytes,
                part_count,
                archive_input,
            )?;
            let pieces = split_file(&split_source, &root, &manifest)?;
            Ok((manifest, pieces))
        })();

        match prepared {
            Ok((manifest, pieces)) => Ok(Self {
                root,
                manifest,
                pieces,
            }),
            Err(error) => {
                let _ = fs::remove_dir_all(&root);
                Err(error)
            }
        }
    }
}

impl Drop for PreparedFragments {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn create_temp_root() -> CoreResult<PathBuf> {
    let base = std::env::temp_dir().join("lanzouyou").join("fragments");
    fs::create_dir_all(&base).map_err(CoreError::io)?;
    for _ in 0..64 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("{}-{sequence}", std::process::id()));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(CoreError::io(error)),
        }
    }
    Err(CoreError::new(
        "temp_unavailable",
        "无法创建分片临时目录",
        true,
    ))
}

fn archive_input_kind(source: &Path) -> CoreResult<ArchiveInputKind> {
    let mut file = File::open(source).map_err(CoreError::io)?;
    let mut magic = [0u8; 6];
    let count = file.read(&mut magic).map_err(CoreError::io)?;
    if count >= 4
        && matches!(
            magic[..4],
            [b'P', b'K', 3, 4] | [b'P', b'K', 5, 6] | [b'P', b'K', 7, 8]
        )
    {
        return Ok(ArchiveInputKind::Zip);
    }
    if count == magic.len() && magic == [0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c] {
        return Ok(ArchiveInputKind::SevenZip);
    }
    Ok(ArchiveInputKind::Plain)
}

fn build_volume_archive(
    source: &Path,
    output: &Path,
    archive_kind: ArchiveInputKind,
    work_root: &Path,
) -> CoreResult<()> {
    match archive_kind {
        ArchiveInputKind::Plain => build_zip_volume_archive(source, output, false),
        ArchiveInputKind::Zip => build_zip_volume_archive(source, output, true),
        ArchiveInputKind::SevenZip => rebuild_seven_zip(source, output, work_root),
    }
}

fn build_zip_volume_archive(source: &Path, output: &Path, rebuild_zip: bool) -> CoreResult<()> {
    let target = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output)
        .map_err(CoreError::io)?;
    let mut writer = ZipWriter::new(target);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    if rebuild_zip {
        let input = File::open(source).map_err(CoreError::io)?;
        let mut archive = ZipArchive::new(input)
            .map_err(|error| CoreError::invalid(format!("无法解压源 ZIP: {error}")))?;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| CoreError::invalid(format!("读取源 ZIP 条目失败: {error}")))?;
            let enclosed = entry
                .enclosed_name()
                .ok_or_else(|| CoreError::invalid("源 ZIP 包含越界路径"))?
                .to_path_buf();
            let name = enclosed.to_string_lossy().replace('\\', "/");
            if name.is_empty() {
                continue;
            }
            if entry.is_dir() {
                writer
                    .add_directory(format!("{name}/").replace("//", "/"), options)
                    .map_err(|error| CoreError::io(format!("重建 ZIP 目录失败: {error}")))?;
            } else {
                writer
                    .start_file(name, options)
                    .map_err(|error| CoreError::io(format!("重建 ZIP 条目失败: {error}")))?;
                io::copy(&mut entry, &mut writer).map_err(CoreError::io)?;
            }
        }
    } else {
        let name = source
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| CoreError::invalid("源文件名必须是 UTF-8"))?;
        validation::safe_filename(name)?;
        writer
            .start_file(name, options)
            .map_err(|error| CoreError::io(format!("创建分卷 ZIP 条目失败: {error}")))?;
        let mut input = File::open(source).map_err(CoreError::io)?;
        io::copy(&mut input, &mut writer).map_err(CoreError::io)?;
    }

    let file = writer
        .finish()
        .map_err(|error| CoreError::io(format!("完成分卷 ZIP 失败: {error}")))?;
    file.sync_all().map_err(CoreError::io)
}

fn rebuild_seven_zip(source: &Path, output: &Path, work_root: &Path) -> CoreResult<()> {
    let unpacked = work_root.join("archive-unpacked");
    fs::create_dir(&unpacked).map_err(CoreError::io)?;
    sevenz_rust2::decompress_file(source, &unpacked)
        .map_err(|error| CoreError::invalid(format!("无法解压源 7z: {error}")))?;
    sevenz_rust2::compress_to_path(&unpacked, output)
        .map_err(|error| CoreError::io(format!("重新制造 7z 失败: {error}")))?;
    let bytes = fs::metadata(output).map_err(CoreError::io)?.len();
    if bytes == 0 {
        return Err(CoreError::io("重新制造的 7z 为空"));
    }
    Ok(())
}

fn split_file(source: &Path, root: &Path, manifest: &FragmentManifest) -> CoreResult<Vec<PathBuf>> {
    let total_bytes = fs::metadata(source).map_err(CoreError::io)?.len();
    let count =
        u64::try_from(manifest.part_count).map_err(|_| CoreError::invalid("分片数量过大"))?;
    let chunk = total_bytes.div_ceil(count);
    let mut source = File::open(source).map_err(CoreError::io)?;
    let mut pieces = Vec::with_capacity(manifest.part_count);
    let mut remaining = total_bytes;
    let mut buffer = vec![0u8; io_buffer_size(total_bytes)];

    for index in 1..=manifest.part_count {
        let file_name = manifest.upload_file_name(index)?;
        let path = root.join(file_name);
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(CoreError::io)?;
        let target = remaining.min(chunk);
        let mut written = 0u64;
        while written < target {
            let wanted = usize::try_from((target - written).min(buffer.len() as u64))
                .unwrap_or(buffer.len());
            let read = source.read(&mut buffer[..wanted]).map_err(CoreError::io)?;
            if read == 0 {
                return Err(CoreError::io("源文件在切片过程中提前结束"));
            }
            output.write_all(&buffer[..read]).map_err(CoreError::io)?;
            written = written.saturating_add(read as u64);
        }
        output.sync_all().map_err(CoreError::io)?;
        remaining = remaining.saturating_sub(written);
        pieces.push(path);
    }
    if remaining != 0 {
        return Err(CoreError::io("分片未覆盖完整源文件"));
    }
    Ok(pieces)
}

fn io_buffer_size(total_bytes: u64) -> usize {
    let parallelism = crate::parallelism::device_parallelism().max(1);
    let cpu_scaled = 64usize
        .saturating_mul(1024)
        .saturating_mul(parallelism.ilog2() as usize + 1);
    let file_scaled = usize::try_from(total_bytes)
        .ok()
        .map(|bytes| bytes.next_power_of_two().min(1024 * 1024))
        .unwrap_or(1024 * 1024);
    cpu_scaled.min(file_scaled).max(8 * 1024)
}

pub(crate) fn reassemble_parts(
    manifest: &FragmentManifest,
    pieces: &[PathBuf],
    destination: &Path,
) -> CoreResult<u64> {
    manifest.validate()?;
    if pieces.len() != manifest.part_count {
        return Err(CoreError::invalid("待重组分片数量不完整"));
    }
    if destination.exists() {
        return Err(CoreError::new("already_exists", "目标文件已存在", false));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(CoreError::io)?;
    }

    match manifest.mode {
        FragmentMode::ByteSplit => concatenate_parts(pieces, destination),
        FragmentMode::ArchiveVolume => {
            let temp = destination.with_extension(format!(
                "{}.lzyou-volume",
                destination
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or("tmp")
            ));
            if temp.exists() {
                fs::remove_file(&temp).map_err(CoreError::io)?;
            }
            let _ = concatenate_parts(pieces, &temp)?;
            let result = if manifest.archive_input {
                fs::rename(&temp, destination)
                    .or_else(|_| {
                        fs::copy(&temp, destination)?;
                        fs::remove_file(&temp)
                    })
                    .map_err(CoreError::io)?;
                fs::metadata(destination).map_err(CoreError::io)?.len()
            } else {
                let extracted =
                    extract_single_archive_file(&temp, &manifest.original_name, destination);
                let _ = fs::remove_file(&temp);
                extracted?
            };
            Ok(result)
        }
    }
}

fn concatenate_parts(pieces: &[PathBuf], destination: &Path) -> CoreResult<u64> {
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(destination)
        .map_err(CoreError::io)?;
    let mut total = 0u64;
    for piece in pieces {
        let mut input = File::open(piece).map_err(CoreError::io)?;
        total = total.saturating_add(io::copy(&mut input, &mut output).map_err(CoreError::io)?);
    }
    output.sync_all().map_err(CoreError::io)?;
    Ok(total)
}

fn extract_single_archive_file(
    archive_path: &Path,
    original_name: &str,
    destination: &Path,
) -> CoreResult<u64> {
    let file = File::open(archive_path).map_err(CoreError::io)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| CoreError::parse(format!("下载的分卷 ZIP 无法打开: {error}")))?;
    let mut entry = archive
        .by_name(original_name)
        .map_err(|_| CoreError::parse("分卷 ZIP 缺少原文件条目"))?;
    if entry.is_dir() {
        return Err(CoreError::parse("分卷 ZIP 原文件条目不是文件"));
    }
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(destination)
        .map_err(CoreError::io)?;
    let bytes = io::copy(&mut entry, &mut output).map_err(CoreError::io)?;
    output.sync_all().map_err(CoreError::io)?;
    Ok(bytes)
}

pub(crate) fn visible_description(value: &str) -> String {
    if value
        .lines()
        .next()
        .is_some_and(|line| line.trim().starts_with(DESCRIPTION_PREFIX))
    {
        value
            .split_once('\n')
            .map(|(_, visible)| visible.trim().to_owned())
            .unwrap_or_default()
    } else {
        value.to_owned()
    }
}

pub(crate) fn preserve_fragment_description(current: &str, visible: &str) -> CoreResult<String> {
    if FragmentManifest::parse_description(current)?.is_none() {
        return Ok(visible.to_owned());
    }
    let marker = current.lines().next().unwrap_or_default().trim();
    if visible.trim().is_empty() {
        Ok(marker.to_owned())
    } else {
        Ok(format!("{marker}\n{}", visible.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_uri_round_trip_sorts_binary_indices() {
        let manifest = FragmentManifest::new(
            FragmentMode::ByteSplit,
            "demo.exe".to_owned(),
            100,
            5,
            false,
        )
        .unwrap();
        assert_eq!(manifest.binary_width, 4);
        assert_eq!(manifest.upload_file_name(5).unwrap(), "0101.exe.apk");
        let text = [
            manifest.part_uri(5, "https://www.lanzoux.com/f5").unwrap(),
            manifest.part_uri(1, "https://www.lanzoux.com/f1").unwrap(),
            manifest.part_uri(4, "https://www.lanzoux.com/f4").unwrap(),
            manifest.part_uri(2, "https://www.lanzoux.com/f2").unwrap(),
            manifest.part_uri(3, "https://www.lanzoux.com/f3").unwrap(),
        ]
        .join("\n");
        let parsed = parse_part_links(&text).unwrap();
        assert_eq!(
            parsed
                .parts
                .iter()
                .map(|part| part.index)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(parsed.manifest.original_name, "demo.exe");
    }

    #[test]
    fn description_marker_round_trip() {
        let manifest = FragmentManifest::new(
            FragmentMode::ArchiveVolume,
            "资料.zip".to_owned(),
            4096,
            9,
            true,
        )
        .unwrap();
        let marker = manifest.description_marker().unwrap();
        assert!(marker.starts_with(DESCRIPTION_PREFIX));
        assert_eq!(
            FragmentManifest::parse_description(&marker).unwrap(),
            Some(manifest)
        );
    }

    #[test]
    fn byte_split_reassembles_original() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("payload.bin");
        let data = (0..8192u32).flat_map(u32::to_le_bytes).collect::<Vec<_>>();
        fs::write(&source, &data).unwrap();
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ByteSplit, 7).unwrap();
        let output = dir.path().join("restored.bin");
        let bytes = reassemble_parts(&prepared.manifest, &prepared.pieces, &output).unwrap();
        assert_eq!(bytes as usize, data.len());
        assert_eq!(fs::read(output).unwrap(), data);
    }

    #[test]
    fn archive_volume_reassembles_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("payload.dat");
        let data = b"archive-volume-payload".repeat(256);
        fs::write(&source, &data).unwrap();
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ArchiveVolume, 3).unwrap();
        assert!(!prepared.manifest.archive_input);
        let output = dir.path().join("payload-restored.dat");
        reassemble_parts(&prepared.manifest, &prepared.pieces, &output).unwrap();
        assert_eq!(fs::read(output).unwrap(), data);
    }

    #[test]
    fn archive_volume_rebuilds_zip_before_split() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.zip");
        {
            let file = File::create(&source).unwrap();
            let mut writer = ZipWriter::new(file);
            writer
                .start_file("inside.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hello").unwrap();
            writer.finish().unwrap();
        }
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ArchiveVolume, 2).unwrap();
        assert!(prepared.manifest.archive_input);
        let output = dir.path().join("rebuilt.zip");
        reassemble_parts(&prepared.manifest, &prepared.pieces, &output).unwrap();
        let mut archive = ZipArchive::new(File::open(output).unwrap()).unwrap();
        let mut inside = String::new();
        archive
            .by_name("inside.txt")
            .unwrap()
            .read_to_string(&mut inside)
            .unwrap();
        assert_eq!(inside, "hello");
    }

    #[test]
    fn archive_volume_detects_zip_by_content_not_extension() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.payload");
        {
            let file = File::create(&source).unwrap();
            let mut writer = ZipWriter::new(file);
            writer
                .start_file("inside.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"magic").unwrap();
            writer.finish().unwrap();
        }
        let prepared = PreparedFragments::prepare(&source, FragmentMode::ArchiveVolume, 2).unwrap();
        assert!(prepared.manifest.archive_input);
    }

    #[test]
    fn archive_volume_rebuilds_seven_zip_before_split() {
        let dir = tempfile::tempdir().unwrap();
        let source_dir = dir.path().join("seven-source");
        fs::create_dir(&source_dir).unwrap();
        fs::write(source_dir.join("inside.txt"), b"seven").unwrap();
        let source = dir.path().join("source.7z");
        sevenz_rust2::compress_to_path(&source_dir, &source).unwrap();

        let prepared = PreparedFragments::prepare(&source, FragmentMode::ArchiveVolume, 2).unwrap();
        assert!(prepared.manifest.archive_input);
        let output = dir.path().join("rebuilt.7z");
        reassemble_parts(&prepared.manifest, &prepared.pieces, &output).unwrap();

        let restored = dir.path().join("restored");
        fs::create_dir(&restored).unwrap();
        sevenz_rust2::decompress_file(&output, &restored).unwrap();
        assert_eq!(fs::read(restored.join("inside.txt")).unwrap(), b"seven");
    }

    #[test]
    fn test_plan_fragment_automatic_uses_confirmed_account_limit() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("large.bin");
        fs::write(&source, vec![0x5a; 25]).unwrap();
        let limit = ConfirmedUploadLimit {
            bytes: 10,
            label: "单个文件大小".to_owned(),
            value: "10 B".to_owned(),
            source: "account_capabilities.singleFileLimit".to_owned(),
        };

        let plan = plan_fragment_upload(
            &source,
            FragmentMode::ByteSplit,
            &FragmentSplitPolicy::Automatic,
            Some(&limit),
        )
        .unwrap();

        assert_eq!(plan.part_count, 3);
        assert_eq!(plan.part_bytes, 9);
        assert_eq!(plan.split_bytes, 25);
        assert_eq!(plan.account_limit.as_ref().unwrap().bytes, 10);
        assert_eq!(plan.decision, "confirmed_account_limit");
    }

    #[test]
    fn test_plan_fragment_manual_parts_and_bytes_are_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("manual.bin");
        fs::write(&source, vec![0x33; 100]).unwrap();

        let parts = plan_fragment_upload(
            &source,
            FragmentMode::ByteSplit,
            &FragmentSplitPolicy::Parts { part_count: 7 },
            None,
        )
        .unwrap();
        assert_eq!(parts.part_count, 7);
        assert_eq!(parts.part_bytes, 15);
        assert_eq!(parts.decision, "manual_part_count");

        let bytes = plan_fragment_upload(
            &source,
            FragmentMode::ByteSplit,
            &FragmentSplitPolicy::PartBytes { part_bytes: 30 },
            None,
        )
        .unwrap();
        assert_eq!(bytes.part_count, 4);
        assert_eq!(bytes.part_bytes, 25);
        assert_eq!(bytes.decision, "manual_part_bytes");
    }

    #[test]
    fn test_plan_fragment_automatic_requires_known_limit() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("unknown.bin");
        fs::write(&source, vec![0x7f; 20]).unwrap();

        let error = plan_fragment_upload(
            &source,
            FragmentMode::ByteSplit,
            &FragmentSplitPolicy::Automatic,
            None,
        )
        .unwrap_err();

        assert_eq!(error.code, "upload_limit_unknown");
    }

    #[test]
    fn test_plan_fragment_archive_volume_uses_generated_archive_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("archive-source.bin");
        fs::write(&source, b"archive plan bytes").unwrap();
        let limit = ConfirmedUploadLimit {
            bytes: 8,
            label: "单个文件大小".to_owned(),
            value: "8 B".to_owned(),
            source: "fixture".to_owned(),
        };

        let plan = plan_fragment_upload(
            &source,
            FragmentMode::ArchiveVolume,
            &FragmentSplitPolicy::Automatic,
            Some(&limit),
        )
        .unwrap();

        assert!(plan.split_bytes > plan.original_bytes);
        assert_eq!(plan.part_count, (plan.split_bytes as usize).div_ceil(8));
        assert!(plan.part_bytes <= 8);
    }
}
