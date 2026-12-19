//! Final download file naming.
//!
//! Lanzou serves the real payload from a CDN whose headers are the only
//! trustworthy source for the stored name. Priority mirrors LanzouPlus:
//! `Content-Disposition` (`filename*` first, then `filename`), the final
//! redirect URL basename, and finally a MIME-derived extension completed on
//! top of the lease name. Every candidate must survive
//! `validation::safe_filename`; otherwise the lease name is returned unchanged.

use reqwest::Url;

use crate::validation;

/// Generic basenames that carry no identity and must not replace a real name.
const GENERIC_BASE_NAMES: &[&str] = &["download", "file", "index", "attachment", "unknown"];

/// Extensions that are placeholders rather than real file types.
const PLACEHOLDER_EXTENSIONS: &[&str] = &["bin", "dat", "tmp"];

pub(crate) fn resolve_download_file_name(
    lease_name: &str,
    content_disposition: Option<&str>,
    final_url: Option<&str>,
    content_type: Option<&str>,
) -> String {
    let lease = lease_name.trim();
    if lease.is_empty() {
        return lease_name.to_owned();
    }
    let mime_extension = content_type.and_then(extension_for_mime);
    let hinted = content_disposition
        .and_then(content_disposition_file_name)
        .or_else(|| {
            final_url.and_then(url_file_base_name).filter(|name| {
                // A bare CDN token (`/file/<id>`) carries no identity; only a
                // basename with a real extension or a MIME hint can be published.
                known_extension(name).is_some() || mime_extension.is_some()
            })
        });

    let candidate = match hinted {
        Some(name) => complete_extension(name, mime_extension),
        None => {
            if known_extension(lease).is_some() {
                lease.to_owned()
            } else {
                complete_extension(lease.to_owned(), mime_extension)
            }
        }
    };
    if candidate == lease
        || validation::safe_filename(&candidate).is_err()
        || generic_base_name(&candidate)
    {
        lease.to_owned()
    } else {
        candidate
    }
}

fn complete_extension(mut name: String, extension: Option<&str>) -> String {
    let Some(extension) = extension else {
        return name;
    };
    if known_extension(&name).is_some() {
        return name;
    }
    while name.ends_with('.') || name.ends_with(' ') {
        name.pop();
    }
    if name.is_empty() {
        return name;
    }
    format!("{name}.{extension}")
}

/// Extracts the file name from a `Content-Disposition` value. RFC 5987
/// `filename*=UTF-8''%E4%B8%AD.apk` wins over a plain `filename=`.
pub(crate) fn content_disposition_file_name(value: &str) -> Option<String> {
    let mut plain = String::new();
    let mut encoded = String::new();
    for part in value.split(';') {
        let item = part.trim();
        let Some((key, raw)) = item.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let raw = raw.trim();
        if key == "filename*" {
            let payload = match raw.find("''") {
                Some(index) => &raw[index + 2..],
                None => raw,
            };
            encoded = unquote(payload);
        } else if key == "filename" {
            plain = unquote(raw);
        }
    }
    let candidate = if encoded.is_empty() { plain } else { encoded };
    sanitize_hint(&candidate)
}

/// Final redirect URL basename, percent-decoded.
pub(crate) fn url_file_base_name(value: &str) -> Option<String> {
    let url = Url::parse(value.trim()).ok()?;
    let segment = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .next_back()?;
    sanitize_hint(&percent_decode(segment))
}

/// Maps the common Lanzou payload MIME types to an extension.
pub(crate) fn extension_for_mime(value: &str) -> Option<&'static str> {
    let media_type = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    Some(match media_type.as_str() {
        "application/vnd.android.package-archive" => "apk",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/pdf" => "pdf",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "application/x-7z-compressed" => "7z",
        "application/x-tar" => "tar",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/epub+zip" => "epub",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "application/json" | "text/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/mp4" => "m4a",
        "video/mp4" => "mp4",
        "video/x-matroska" => "mkv",
        _ => return None,
    })
}

fn sanitize_hint(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() {
        return None;
    }
    if validation::safe_filename(name).is_err() || generic_base_name(name) {
        return None;
    }
    Some(name.to_owned())
}

fn generic_base_name(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    GENERIC_BASE_NAMES.contains(&lowered.as_str())
}

fn known_extension(name: &str) -> Option<String> {
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    let extension = name[dot + 1..].to_ascii_lowercase();
    if extension.is_empty()
        || extension.len() > 12
        || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || PLACEHOLDER_EXTENSIONS.contains(&extension.as_str())
    {
        return None;
    }
    Some(extension)
}

fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(trimmed);
    if unquoted.as_bytes().windows(3).any(|window| {
        window[0] == b'%' && window[1].is_ascii_hexdigit() && window[2].is_ascii_hexdigit()
    }) {
        percent_decode(unquoted)
    } else {
        unquoted.to_owned()
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_content_disposition_wins_and_filename_star_is_decoded() {
        let value = "attachment; filename=\"fallback.zip\"; filename*=UTF-8''%E5%B7%A5%E5%85%B7.apk";
        assert_eq!(
            resolve_download_file_name(
                "lease.bin",
                Some(value),
                Some("https://cdn.example/dir/other.zip"),
                Some("application/zip")
            ),
            "工具.apk"
        );
    }

    #[test]
    fn test_plain_content_disposition_is_used_when_no_encoded_name() {
        assert_eq!(
            resolve_download_file_name(
                "lease.apk",
                Some("attachment; filename=\"真实 名称.zip\""),
                None,
                None
            ),
            "真实 名称.zip"
        );
    }

    #[test]
    fn test_final_url_basename_is_percent_decoded_before_mime_completion() {
        assert_eq!(
            resolve_download_file_name(
                "lease.apk",
                None,
                Some("https://cdn.example/file/%E5%B7%A5%E5%85%B7.apk?token=1"),
                None
            ),
            "工具.apk"
        );
        assert_eq!(
            resolve_download_file_name(
                "lease",
                None,
                Some("https://cdn.example/file/download"),
                None
            ),
            "lease"
        );
        assert_eq!(
            resolve_download_file_name("lease.apk", None, Some("https://cdn.example/file/token"), None),
            "lease.apk"
        );
    }

    #[test]
    fn test_mime_extension_completes_missing_or_placeholder_extension() {
        assert_eq!(
            resolve_download_file_name(
                "工具",
                None,
                None,
                Some("application/vnd.android.package-archive")
            ),
            "工具.apk"
        );
        assert_eq!(
            resolve_download_file_name("工具.bin", None, None, Some("application/zip")),
            "工具.bin.zip"
        );
        assert_eq!(
            resolve_download_file_name(
                "lease.apk",
                Some("attachment; filename*=UTF-8''payload"),
                None,
                Some("application/vnd.android.package-archive")
            ),
            "payload.apk"
        );
    }

    #[test]
    fn test_invalid_or_missing_hints_fall_back_to_lease_name() {
        for value in [
            "attachment; filename=\"../escape.apk\"",
            "attachment; filename=\"\"",
            "attachment; filename=\"C:\\evil.apk\"",
            "attachment; filename=\"CON.apk\"",
            "",
        ] {
            assert_eq!(
                resolve_download_file_name("lease.apk", Some(value), None, None),
                "lease.apk"
            );
        }
        assert_eq!(
            resolve_download_file_name("lease.apk", None, Some("not a url"), None),
            "lease.apk"
        );
        assert_eq!(resolve_download_file_name("lease", None, None, None), "lease");
    }

    #[test]
    fn test_extension_lookup_ignores_parameters_and_unknown_types() {
        assert_eq!(
            extension_for_mime("application/vnd.android.package-archive; charset=utf-8"),
            Some("apk")
        );
        assert_eq!(extension_for_mime("application/octet-stream"), None);
        assert_eq!(content_disposition_file_name("inline"), None);
    }
}
