//! Portable asset bytes for `LZPMarket` projects.
//!
//! One project asset resolves from exactly one of three interchangeable
//! sources: a local file, an HTTPS URL, or the bytes themselves, carried as
//! plain base64 JSON. The embedded form is what makes a project portable: an
//! exported document can be moved to another machine, the original file can be
//! deleted, and a later package still publishes the identical image bytes.
//!
//! The embedded bytes are ordinary base64 inside the plaintext project JSON,
//! never encryption. Only a published archive seals anything, and it seals just
//! its source file through `LZP1`, which [`crate::lzpmarket_package`] owns.

use std::collections::HashSet;

use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::error::{CoreError, CoreResult};

/// Encodes embedded asset content. Base64 is the JSON-safe spelling of raw
/// bytes, so a project export stays a plain readable document.
pub(crate) fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Decodes embedded asset content under the caller's byte ceiling, so a
/// hand-edited document cannot smuggle an unbounded buffer into a package.
pub(crate) fn decode(value: &str, limit: usize) -> CoreResult<Vec<u8>> {
    let bytes = STANDARD
        .decode(value.trim().as_bytes())
        .map_err(|_| CoreError::invalid("工程图片 base64 内容无效"))?;
    if bytes.is_empty() {
        return Err(CoreError::invalid("工程图片内容为空"));
    }
    if bytes.len() > limit {
        return Err(CoreError::invalid("工程图片超过容量上限"));
    }
    Ok(bytes)
}

/// The real image format of the bytes, so an auto-downloaded asset is named
/// `assets/icon.png` when the server actually sent a PNG and never carries a
/// misleading extension.
pub(crate) fn extension(bytes: &[u8]) -> CoreResult<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Ok("png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok("jpg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Ok("gif");
    }
    if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && bytes[8..12] == *b"WEBP" {
        return Ok("webp");
    }
    if bytes.starts_with(b"BM") {
        return Ok("bmp");
    }
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        return Ok("ico");
    }
    Err(CoreError::invalid("工程图片格式无法识别"))
}

/// First free `assets/<stem>.<extension>` name. An auto-downloaded image never
/// overwrites a path the author already declared.
pub(crate) fn free_path(
    assets_prefix: &str,
    stem: &str,
    extension: &str,
    taken: &HashSet<String>,
) -> String {
    let first = format!("{assets_prefix}{stem}.{extension}");
    if !taken.contains(&first) {
        return first;
    }
    for index in 1..=u32::MAX {
        let candidate = format!("{assets_prefix}{stem}-{index}.{extension}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    first
}
