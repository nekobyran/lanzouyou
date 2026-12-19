//! LZP1 publication codec for LZPMarket repositories, shared byte for byte with
//! the Java client (`cc.nkbr.lanzouplus.MarketSourceCodec`) and the Rust service
//! (`project/lanzouyou-market/src/market_repositories/codec.rs`).
//!
//! Fixed layout from `docs/lzpmarket-protocol.md`:
//!
//! ```text
//! [0..4)    ASCII "LZP1"
//! [4..20)   random 16-byte IV == the initial AES-CTR counter block
//! [20..)    AES-128-CTR ciphertext (length == the zlib Deflate stream length)
//! ```
//!
//! The plaintext is a zlib stream (Deflate level 9) of the UTF-8 `v: 2` source
//! JSON, capped at 8 MiB. AES runs `NoPadding` with the published ASCII format
//! key `LanzouPlusMarket` and a 128-bit big-endian counter, which is what
//! `AES/CTR/NoPadding` does on the Java side. The key is a protocol constant and
//! carries no confidentiality role.
//!
//! Only this crate's existing `aes = "0.9"` (`aes::cipher::{Array,
//! BlockCipherEncrypt, KeyInit}`, the same API `premium/crypto.rs` already
//! compiles against) drives the cipher: the counter blocks are built and
//! incremented here instead of pulling in `ctr`, so no second `cipher` /
//! `crypto-common` version enters the lock file.
//!
//! Open-source implementations consulted (algorithm ideas only, no code copied):
//! RustCrypto `block-modes` (`Ctr128BE` increment semantics) and
//! `rust-lang/flate2-rs` (zlib framing around raw DEFLATE, RFC 1950/1951).

use std::{
    cmp::Ordering,
    collections::HashSet,
    io::{Read, Write},
};

use aes::{
    cipher::{Array, BlockCipherEncrypt, KeyInit},
    Aes128,
};
use rand::{rngs::OsRng, RngCore};
use unicode_normalization::UnicodeNormalization;

use crate::error::{CoreError, CoreResult};

/// Published protocol key: ASCII `LanzouPlusMarket`, 16 bytes == AES-128.
pub(crate) const FORMAT_KEY: &[u8; 16] = b"LanzouPlusMarket";
/// Container magic prefix.
pub(crate) const MAGIC: &[u8; 4] = b"LZP1";
/// IV / initial counter block length.
pub(crate) const IV_LEN: usize = 16;
/// Magic length in bytes.
pub(crate) const MAGIC_LEN: usize = 4;
/// Header length: magic plus IV.
pub(crate) const HEADER_LEN: usize = MAGIC_LEN + IV_LEN;

/// Shared plaintext ceiling for one source document: 8 MiB of UTF-8 JSON.
pub(crate) const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Ceiling for the container itself. zlib level 9 on real source JSON stays far
/// below this; the headroom only covers already-incompressible input, and
/// reading stops here so a hostile file cannot stream unbounded bytes into
/// memory.
pub(crate) const MAX_ENCRYPTED_BYTES: usize = MAX_SOURCE_BYTES + 512 * 1024;

/// Opens one `LZP1` container into the plaintext UTF-8 source document bytes.
///
/// The caller decides what to do with the bytes (parse JSON, validate a source
/// document, ...); this layer only enforces the container contract.
pub(crate) fn decode(data: &[u8]) -> CoreResult<Vec<u8>> {
    if data.len() > MAX_ENCRYPTED_BYTES {
        return Err(CoreError::new(
            "lzp_too_large",
            "LZP1 文件超过允许的大小",
            false,
        ));
    }
    if data.len() < HEADER_LEN {
        return Err(CoreError::new("lzp_truncated", "LZP1 数据不完整", false));
    }
    if &data[..MAGIC_LEN] != MAGIC {
        return Err(CoreError::new("lzp_bad_magic", "不是 LZP1 发布文件", false));
    }

    let mut iv = [0u8; IV_LEN];
    iv.copy_from_slice(&data[MAGIC_LEN..HEADER_LEN]);
    let mut body = data[HEADER_LEN..].to_vec();

    let cipher = Aes128::new(&Array::from(*FORMAT_KEY));
    apply_keystream(&cipher, &iv, &mut body);

    inflate_zlib(&body)
}

/// Encodes a plaintext source document into one `LZP1` container, using a fresh
/// random IV from the operating system.
pub(crate) fn encode(plain: &[u8]) -> CoreResult<Vec<u8>> {
    let mut iv = [0u8; IV_LEN];
    OsRng.fill_bytes(&mut iv);
    encode_with_iv(plain, &iv)
}

/// Deterministic container builder with a caller supplied IV. It mirrors the
/// Java `encodeWithIv`/`ctr` pair and is what the interoperability tests use, so
/// a fixed IV can be checked against the foreign fixtures.
pub(crate) fn encode_with_iv(plain: &[u8], iv: &[u8; IV_LEN]) -> CoreResult<Vec<u8>> {
    if plain.len() > MAX_SOURCE_BYTES {
        return Err(CoreError::new(
            "lzp_source_too_large",
            "源文档超过 8 MiB 上限",
            false,
        ));
    }
    let mut body = deflate_zlib(plain)?;
    let cipher = Aes128::new(&Array::from(*FORMAT_KEY));
    apply_keystream(&cipher, iv, &mut body);

    let mut output = Vec::with_capacity(HEADER_LEN + body.len());
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(iv);
    output.extend_from_slice(&body);
    Ok(output)
}

/// AES-128-CTR across the whole buffer. CTR is symmetric, so encryption and
/// decryption are the same transform.
fn apply_keystream(cipher: &Aes128, iv: &[u8; IV_LEN], data: &mut [u8]) {
    let mut counter = *iv;
    let mut offset = 0usize;
    while offset < data.len() {
        let mut block = Array::from(counter);
        cipher.encrypt_block(&mut block);
        let take = (data.len() - offset).min(IV_LEN);
        for index in 0..take {
            data[offset + index] ^= block[index];
        }
        offset += take;
        increment_counter(&mut counter);
    }
}

/// Increments the 128-bit counter as one big-endian integer, carrying toward the
/// more significant bytes. `ctr::Ctr128BE` and Java `AES/CTR/NoPadding` agree
/// with this, so the byte order is externally fixed.
fn increment_counter(counter: &mut [u8; IV_LEN]) {
    for index in (0..IV_LEN).rev() {
        counter[index] = counter[index].wrapping_add(1);
        if counter[index] != 0 {
            return;
        }
    }
}

fn inflate_zlib(compressed: &[u8]) -> CoreResult<Vec<u8>> {
    let mut decoder =
        flate2::read::ZlibDecoder::new(compressed).take((MAX_SOURCE_BYTES + 1) as u64);
    let mut output = Vec::new();
    decoder
        .read_to_end(&mut output)
        .map_err(|_| CoreError::new("lzp_bad_zlib", "LZP1 解压失败或数据已损坏", false))?;
    if output.len() > MAX_SOURCE_BYTES {
        return Err(CoreError::new(
            "lzp_source_too_large",
            "源文档超过 8 MiB 上限",
            false,
        ));
    }
    if output.is_empty() {
        return Err(CoreError::new(
            "lzp_bad_zlib",
            "LZP1 解压失败或数据已损坏",
            false,
        ));
    }
    Ok(output)
}

fn deflate_zlib(plain: &[u8]) -> CoreResult<Vec<u8>> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(9));
    encoder
        .write_all(plain)
        .map_err(|_| CoreError::new("lzp_bad_zlib", "LZP1 压缩失败", false))?;
    encoder
        .finish()
        .map_err(|_| CoreError::new("lzp_bad_zlib", "LZP1 压缩失败", false))
}

/// Documented category name ceiling, in Unicode characters.
pub(crate) const MAX_CATEGORY_CHARS: usize = 48;

/// Normalizes one category name: leading/trailing whitespace is dropped and each
/// inner whitespace run collapses to a single space. Empty results and names
/// over [`MAX_CATEGORY_CHARS`] are unusable and yield `None`.
///
/// The order is the one the Java client uses in
/// `SourceCategories.name`: **NFKC first**, then whitespace folding, then trim.
/// NFKC runs first so full-width forms such as `ＡＩ` collapse onto their ASCII
/// spellings and stop being separate categories; folding after it also turns a
/// non-breaking space into the same single space as any other whitespace run.
pub(crate) fn normalize_category(raw: &str) -> Option<String> {
    let folded: String = raw.nfkc().collect();
    let mut output = String::with_capacity(folded.len());
    let mut pending_space = false;
    for character in folded.chars() {
        if character.is_whitespace() {
            if !output.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            output.push(' ');
            pending_space = false;
        }
        output.push(character);
    }
    if output.is_empty() || output.chars().count() > MAX_CATEGORY_CHARS {
        return None;
    }
    Some(output)
}

/// Normalizes a category list: names are whitespace-folded, blanks and
/// case-equivalent duplicates are removed, and first-seen order is preserved.
/// Unusable names are dropped, so a caller that must reject them validates
/// separately.
///
/// This is the single shared normalizer: the source registry and the repository
/// client both call it instead of keeping a private copy, so a category name can
/// never be normalized two different ways inside the app.
pub(crate) fn normalize_categories<I, S>(categories: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in categories {
        let Some(name) = normalize_category(raw.as_ref()) else {
            continue;
        };
        if seen.insert(name.to_lowercase()) {
            ordered.push(name);
        }
    }
    ordered
}

/// Compares two version strings under the declared comparison mode, matching the
/// Java `MarketRepository.compareVersions` contract that the repository client
/// uses for update detection.
///
/// * `integer` accepts digits only and compares numerically, so `10` is newer
///   than `9` and any precision is preserved without an integer overflow;
/// * `date` accepts `YYYY.MM.DD` with `-`, `_` or `.` separators plus an
///   optional revision segment;
/// * `semantic` accepts `MAJOR.MINOR.PATCH` with an optional `-prerelease` and
///   an optional `+build`, where a plain release outranks a prerelease and build
///   metadata is ignored for ordering.
///
/// A value that does not match its mode is a caller error, not a comparison.
pub(crate) fn compare_versions(mode: &str, left: &str, right: &str) -> CoreResult<Ordering> {
    match mode {
        "integer" => {
            if !is_digits(left) || !is_digits(right) {
                return Err(CoreError::invalid("整数版本号只能包含数字"));
            }
            Ok(compare_integer_text(left, right))
        }
        "date" => {
            let left_parts = normalize_date(left)?;
            let right_parts = normalize_date(right)?;
            let left_slices: Vec<&str> = left_parts.iter().map(String::as_str).collect();
            let right_slices: Vec<&str> = right_parts.iter().map(String::as_str).collect();
            Ok(compare_parts(&left_slices, &right_slices))
        }
        "semantic" => compare_semantic(left, right),
        _ => Err(CoreError::invalid(
            "请选择 semantic、date 或 integer 版本格式",
        )),
    }
}

fn compare_semantic(left: &str, right: &str) -> CoreResult<Ordering> {
    let (left_core, left_pre) = split_semantic(left)?;
    let (right_core, right_pre) = split_semantic(right)?;
    let ordering = compare_parts(&left_core, &right_core);
    if ordering != Ordering::Equal {
        return Ok(ordering);
    }
    match (left_pre, right_pre) {
        // A release outranks any prerelease of the same core version.
        (None, None) => Ok(Ordering::Equal),
        (None, Some(_)) => Ok(Ordering::Greater),
        (Some(_), None) => Ok(Ordering::Less),
        (Some(left_pre), Some(right_pre)) => Ok(compare_parts(&left_pre, &right_pre)),
    }
}

/// Splits one semantic version into its dot-separated core and its optional
/// prerelease identifiers, validating the documented grammar and discarding
/// build metadata.
fn split_semantic(value: &str) -> CoreResult<(Vec<&str>, Option<Vec<&str>>)> {
    const MESSAGE: &str = "语义版本使用 1.0.0，可追加 -alpha.1";
    let without_build = match value.split_once('+') {
        Some((head, build)) if !build.is_empty() && build.chars().all(is_identifier_char) => head,
        Some(_) => return Err(CoreError::invalid(MESSAGE)),
        None => value,
    };
    match without_build.split_once('-') {
        Some((head, pre)) => {
            // The prerelease body is the same character class the Java grammar
            // uses (`[0-9A-Za-z.-]+`), so `1.0.0-a..b` stays accepted here too.
            if pre.is_empty()
                || !pre.chars().all(is_identifier_char)
                || !is_three_numeric_parts(head)
            {
                return Err(CoreError::invalid(MESSAGE));
            }
            Ok((head.split('.').collect(), Some(pre.split('.').collect())))
        }
        None if is_three_numeric_parts(without_build) => {
            Ok((without_build.split('.').collect(), None))
        }
        None => Err(CoreError::invalid(MESSAGE)),
    }
}

/// Validates and normalizes a date version, returning its dot-separated parts.
fn normalize_date(value: &str) -> CoreResult<Vec<String>> {
    let invalid = || CoreError::invalid("日期版本使用 YYYY.MM.DD 或 YYYY-MM-DD，可追加修订号");
    let normalized: String = value
        .chars()
        .map(|character| match character {
            '-' | '_' => '.',
            other => other,
        })
        .collect();
    let parts: Vec<String> = normalized.split('.').map(str::to_owned).collect();
    if parts.len() != 3 && parts.len() != 4 {
        return Err(invalid());
    }
    let widths = [4usize, 2, 2];
    for (part, width) in parts[..3].iter().zip(widths) {
        if part.len() != width || !is_digits(part) {
            return Err(invalid());
        }
    }
    if let Some(revision) = parts.get(3) {
        if !is_digits(revision) {
            return Err(invalid());
        }
    }
    Ok(parts)
}

fn compare_parts(left: &[&str], right: &[&str]) -> Ordering {
    for (left, right) in left.iter().zip(right.iter()) {
        let ordering = match (is_digits(left), is_digits(right)) {
            (true, true) => compare_integer_text(left, right),
            // A purely numeric identifier sorts below an alphanumeric one.
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.cmp(right),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

/// Compares two decimal strings as integers without a bignum: leading zeros are
/// dropped, then the longer digit run is larger and equal-length runs compare
/// lexicographically.
fn compare_integer_text(left: &str, right: &str) -> Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_identifier_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '.')
}

fn is_three_numeric_parts(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_digits(part))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"version":2,"sources":[{"v":2,"id":"demo","kind":1,"title":"工具","url":"","categories":["蓝奏云源"],"members":[]}]}"#;

    #[test]
    fn test_round_trip_is_byte_exact() {
        let iv = [7u8; IV_LEN];
        let encoded = encode_with_iv(SAMPLE.as_bytes(), &iv).expect("encode");
        assert_eq!(&encoded[..MAGIC_LEN], MAGIC.as_slice());
        assert_eq!(decode(&encoded).expect("decode"), SAMPLE.as_bytes());
    }

    #[test]
    fn test_random_iv_still_round_trips() {
        let encoded = encode(SAMPLE.as_bytes()).expect("encode");
        assert_eq!(&encoded[..MAGIC_LEN], MAGIC.as_slice());
        assert_eq!(decode(&encoded).expect("decode"), SAMPLE.as_bytes());
    }

    #[test]
    fn test_iv_changes_ciphertext_but_not_plaintext() {
        let first = encode_with_iv(SAMPLE.as_bytes(), &[1u8; IV_LEN]).expect("encode");
        let second = encode_with_iv(SAMPLE.as_bytes(), &[2u8; IV_LEN]).expect("encode");
        assert_ne!(first, second);
        assert_eq!(
            decode(&first).expect("decode"),
            decode(&second).expect("decode")
        );
    }

    #[test]
    fn test_header_and_size_failures_are_reported() {
        let truncated = decode(b"LZP1").expect_err("short");
        assert_eq!(truncated.code, "lzp_truncated");

        let bad_magic = decode(&[0u8; HEADER_LEN]).expect_err("magic");
        assert_eq!(bad_magic.code, "lzp_bad_magic");

        let mut oversized = Vec::new();
        oversized.extend_from_slice(MAGIC);
        oversized.extend_from_slice(&[0u8; IV_LEN]);
        oversized.resize(MAX_ENCRYPTED_BYTES + 1, 0);
        assert_eq!(decode(&oversized).expect_err("large").code, "lzp_too_large");
    }

    #[test]
    fn test_random_ciphertext_is_rejected_not_guessed() {
        let mut payload = Vec::new();
        payload.extend_from_slice(MAGIC);
        payload.extend_from_slice(&[9u8; IV_LEN]);
        payload.extend_from_slice(&[0x5au8; 64]);
        assert_eq!(decode(&payload).expect_err("zlib").code, "lzp_bad_zlib");
    }

    #[test]
    fn test_over_limit_plaintext_is_rejected_at_encode_time() {
        let oversized = vec![b'a'; MAX_SOURCE_BYTES + 16];
        let error = encode_with_iv(&oversized, &[3u8; IV_LEN]).expect_err("too large");
        assert_eq!(error.code, "lzp_source_too_large");
    }

    #[test]
    fn test_decode_rejects_a_container_that_inflates_past_eight_mebibytes() {
        // `encode_with_iv` already refuses an over-limit plaintext, so the
        // hostile container is built directly here: 8 MiB + 16 bytes of one
        // repeated byte stay tiny after Deflate, so the container itself passes
        // the byte cap and only the decode-side inflation ceiling can stop it.
        let oversized = vec![b'a'; MAX_SOURCE_BYTES + 16];
        let mut body = deflate_zlib(&oversized).expect("deflate");
        assert!(body.len() < MAX_ENCRYPTED_BYTES);

        let iv = [3u8; IV_LEN];
        let cipher = Aes128::new(&Array::from(*FORMAT_KEY));
        apply_keystream(&cipher, &iv, &mut body);

        let mut container = Vec::with_capacity(HEADER_LEN + body.len());
        container.extend_from_slice(MAGIC);
        container.extend_from_slice(&iv);
        container.extend_from_slice(&body);
        let error = decode(&container).expect_err("inflated payload");
        assert_eq!(error.code, "lzp_source_too_large");
    }

    #[test]
    fn test_counter_increments_big_endian_across_a_byte_boundary() {
        let cipher = Aes128::new(&Array::from(*FORMAT_KEY));
        // IV with a maximal low byte: the second block must use counter
        // `00 .. 00 01 00`, i.e. the carry lands in byte 14 (little-endian would
        // put it in byte 2 and fail here).
        let mut iv = [0u8; IV_LEN];
        iv[IV_LEN - 1] = 0xff;
        let mut data = [0u8; 32];
        apply_keystream(&cipher, &iv, &mut data);

        let expected_counter = [0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        let mut expected = Array::from(expected_counter);
        cipher.encrypt_block(&mut expected);
        assert_eq!(&data[16..], &expected[..]);

        // And the plain low-byte carry: `00 .. 00 01`.
        let mut data = [0u8; 32];
        apply_keystream(&cipher, &[0u8; IV_LEN], &mut data);
        let mut expected = Array::from([0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        cipher.encrypt_block(&mut expected);
        assert_eq!(&data[16..], &expected[..]);
    }

    /// Real cross-language interop: decode the Java/Python container produced by
    /// the `verification/v188/market-codec` gate. The fixtures are checked-in
    /// evidence and are required, so a missing file fails the test instead of
    /// passing silently.
    #[test]
    fn test_decodes_the_cross_language_interop_container() {
        let container = require_fixture("interop-container.lzp");
        let expected = require_fixture("interop-plain.bin");
        assert_eq!(&container[..MAGIC_LEN], MAGIC.as_slice());
        let fixture_iv: [u8; IV_LEN] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        assert_eq!(&container[MAGIC_LEN..HEADER_LEN], fixture_iv.as_slice());
        // A 15 KiB document crosses many 16-byte counter blocks, so a wrong
        // counter width or endianness cannot survive this comparison.
        assert!(expected.len() > 512);
        let plaintext = decode(container).expect("interop container");
        assert_eq!(plaintext.as_slice(), expected);
    }

    /// The Java gate's re-encode of the same fixture must decode to the same
    /// plaintext, proving both foreign encoders agree with this decoder.
    #[test]
    fn test_decodes_the_java_encoded_interop_container() {
        let container = require_fixture("java-encode-interop.lzp");
        let expected = require_fixture("interop-plain.bin");
        assert_eq!(
            decode(container).expect("java container").as_slice(),
            expected
        );
    }

    /// Re-encoding the fixture plaintext with the fixture IV still round-trips
    /// through this codec, which is the invariant the repository client depends
    /// on. Byte-for-byte equality with the foreign container is not asserted:
    /// Deflate streams from Java/Python zlib and from flate2 are both valid but
    /// not required to be identical.
    #[test]
    fn test_reencoding_the_fixture_plaintext_round_trips() {
        let container = require_fixture("interop-container.lzp");
        let mut iv = [0u8; IV_LEN];
        iv.copy_from_slice(&container[MAGIC_LEN..HEADER_LEN]);
        let plaintext = decode(container).expect("decode");
        let rebuilt = encode_with_iv(&plaintext, &iv).expect("encode");
        assert_eq!(decode(&rebuilt).expect("decode again"), plaintext);
    }

    /// The checked-in Java/Python interop fixtures, copied byte for byte from
    /// `verification/v188/market-codec`. They are embedded at compile time so
    /// this crate's tests run standalone, with no walk up to a repository root.
    fn require_fixture(name: &str) -> &'static [u8] {
        match name {
            "interop-container.lzp" => {
                include_bytes!("../tests/fixtures/lzpmarket/interop-container.lzp")
            }
            "interop-plain.bin" => {
                include_bytes!("../tests/fixtures/lzpmarket/interop-plain.bin")
            }
            "java-encode-interop.lzp" => {
                include_bytes!("../tests/fixtures/lzpmarket/java-encode-interop.lzp")
            }
            other => panic!("未知的 LZP1 互读夹具 {other}"),
        }
    }
}
#[test]
fn test_categories_are_whitespace_folded_and_de_duplicated() {
    let input = [
        "  工具  ".to_owned(),
        "工具".to_owned(),
        "Tools".to_owned(),
        "tools".to_owned(),
        String::new(),
        "   ".to_owned(),
        "辅助 工具".to_owned(),
        "辅助   工具".to_owned(),
        "名".repeat(MAX_CATEGORY_CHARS + 1),
    ];
    assert_eq!(
        normalize_categories(&input),
        vec!["工具", "Tools", "辅助 工具"]
    );
    assert_eq!(normalize_category("   "), None);
    assert_eq!(normalize_category(" 工具 "), Some("工具".to_owned()));
    assert!(normalize_category(&"名".repeat(MAX_CATEGORY_CHARS + 1)).is_none());
}

/// NFKC runs before whitespace folding, exactly like the Java
/// `SourceCategories.name`, so full-width forms collapse onto their ASCII
/// spellings and a non-breaking space folds like any other whitespace.
#[test]
fn test_categories_are_nfkc_folded_like_the_java_client() {
    // Full width `ＡＩ` and ASCII `AI` are the same category.
    assert_eq!(
        normalize_category("\u{ff21}\u{ff29}"),
        Some("AI".to_owned())
    );
    assert_eq!(
        normalize_categories(["ＡＩ".to_owned(), "AI".to_owned(), "Ai".to_owned()]),
        vec!["AI"]
    );
    // No-break space and narrow no-break space are whitespace too.
    assert_eq!(
        normalize_category("辅助\u{00a0}工具"),
        Some("辅助 工具".to_owned())
    );
    assert_eq!(
        normalize_category("\u{202f}工具\u{202f}"),
        Some("工具".to_owned())
    );
    // A full width digit folds onto the ASCII digit.
    assert_eq!(normalize_category("１８８"), Some("188".to_owned()));
}

#[test]
fn test_integer_versions_compare_numerically_not_lexically() {
    assert_eq!(
        compare_versions("integer", "188", "99").unwrap(),
        Ordering::Greater
    );
    assert_eq!(
        compare_versions("integer", "010", "10").unwrap(),
        Ordering::Equal
    );
    assert_eq!(
        compare_versions("integer", "9", "10").unwrap(),
        Ordering::Less
    );
    // A value beyond u64 still compares exactly.
    assert_eq!(
        compare_versions(
            "integer",
            "10000000000000000000000",
            "9999999999999999999999"
        )
        .unwrap(),
        Ordering::Greater
    );
    assert!(compare_versions("integer", "1.0", "2").is_err());
}

#[test]
fn test_date_versions_accept_all_separators_and_revision() {
    assert_eq!(
        compare_versions("date", "2026-10-16", "2026_10_15").unwrap(),
        Ordering::Greater
    );
    assert_eq!(
        compare_versions("date", "2026.10.16", "2026-10-16").unwrap(),
        Ordering::Equal
    );
    assert_eq!(
        compare_versions("date", "2026.10.16.1", "2026.10.16").unwrap(),
        Ordering::Greater
    );
    assert_eq!(
        compare_versions("date", "2026.10.16.2", "2026.10.16.10").unwrap(),
        Ordering::Less
    );
    for bad in ["2026-1-16", "2026.10", "26.10.16", "2026.10.16.1x"] {
        assert!(
            compare_versions("date", bad, "2026.10.16").is_err(),
            "{bad}"
        );
    }
}

#[test]
fn test_semantic_versions_rank_release_above_prerelease_and_ignore_build() {
    assert_eq!(
        compare_versions("semantic", "1.0.0", "1.0.0").unwrap(),
        Ordering::Equal
    );
    assert_eq!(
        compare_versions("semantic", "1.0.0", "1.0.0-alpha.1").unwrap(),
        Ordering::Greater
    );
    assert_eq!(
        compare_versions("semantic", "1.0.0+build.9", "1.0.0+build.1").unwrap(),
        Ordering::Equal
    );
    assert_eq!(
        compare_versions("semantic", "2.0.0", "1.9.9").unwrap(),
        Ordering::Greater
    );
    assert_eq!(
        compare_versions("semantic", "1.0.0-alpha.2", "1.0.0-alpha.10").unwrap(),
        Ordering::Less
    );
    for bad in ["1.0", "1.0.0.0", "v1.0.0", "1.0.0-", "1.0.0+"] {
        assert!(compare_versions("semantic", bad, "1.0.0").is_err(), "{bad}");
    }
    assert!(compare_versions("sha", "1", "2").is_err());
}
