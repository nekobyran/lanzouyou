use std::{
    io::{Cursor, Read},
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{imageops::FilterType, DynamicImage, ImageFormat, ImageReader, Limits};
use reqwest::{
    blocking::{Client, Response},
    header::{ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, USER_AGENT},
    redirect::Policy,
    Url,
};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};

use super::{
    session::ANDROID_USER_AGENT,
    url::{is_public_ip, reject_explicit_port_reference},
};

pub(crate) const MAX_ASSET_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ASSET_REDIRECTS: usize = 3;
const MAX_DECODE_DIMENSION: u32 = 4_096;
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssetPurpose {
    Image,
    Icon,
}

impl AssetPurpose {
    fn byte_limit(self) -> usize {
        match self {
            Self::Image => MAX_IMAGE_BYTES,
            Self::Icon => MAX_ASSET_BYTES,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LibraryAsset {
    pub media_type: &'static str,
    pub bytes_base64: String,
}

#[derive(Clone, Debug)]
enum AssetPolicy {
    Production,
    #[cfg(test)]
    Test {
        origin: String,
    },
}

pub(crate) fn fetch_asset(value: &str, purpose: AssetPurpose) -> CoreResult<LibraryAsset> {
    if let Some(source) = super::cloud_content::source_for(value)? {
        return normalize_asset(
            &super::cloud_content::read_file(&source, purpose.byte_limit())?,
            purpose,
        );
    }
    if let Ok(candidates) = crate::github_public_transport::candidate_urls(value) {
        let candidates = candidates
            .into_iter()
            .map(|url| url.to_string())
            .collect::<Vec<_>>();
        return fetch_public_github_candidates(&candidates, purpose, &AssetPolicy::Production);
    }
    fetch_asset_with_policy(value, purpose, AssetPolicy::Production)
}

fn fetch_public_github_candidates(
    candidates: &[String],
    purpose: AssetPurpose,
    policy: &AssetPolicy,
) -> CoreResult<LibraryAsset> {
    let mut last_error = None;
    for candidate in candidates {
        match fetch_asset_with_policy(candidate, purpose, policy.clone()) {
            Ok(asset) => return Ok(asset),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| CoreError::remote("图标请求失败", true)))
}

fn fetch_asset_with_policy(
    value: &str,
    purpose: AssetPurpose,
    policy: AssetPolicy,
) -> CoreResult<LibraryAsset> {
    let initial = validate_asset_syntax(value, &policy)?;
    let mut client = build_client(&initial, &policy)?;
    let mut current = initial.clone();
    let mut redirects = 0usize;
    loop {
        let response = client
            .get(current.clone())
            .header(USER_AGENT, ANDROID_USER_AGENT)
            .header(
                ACCEPT,
                "image/png,image/jpeg,image/gif,image/webp,image/bmp,image/x-icon",
            )
            .send()
            .map_err(CoreError::from_reqwest)?;
        if response.status().is_redirection() {
            if redirects >= MAX_ASSET_REDIRECTS {
                return Err(CoreError::remote("图标跳转次数过多", false));
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| CoreError::parse("图标跳转缺少地址"))?;
            if matches!(policy, AssetPolicy::Production) {
                reject_explicit_port_reference(location)
                    .map_err(|_| CoreError::parse("图标跳转包含显式端口"))?;
            }
            let next = current
                .join(location)
                .map_err(|_| CoreError::parse("图标跳转地址无效"))?;
            let next = validate_asset_syntax(next.as_str(), &policy)?;
            redirects += 1;
            match resolve_asset_redirect(&current, &next)? {
                AssetRedirect::SameOrigin => {}
                AssetRedirect::GithubAvatarCdn => {
                    // The publisher avatar entry is the one cross-origin hop
                    // the market needs. The client is rebuilt here, so the new
                    // host's own address binding is verified before the
                    // request leaves.
                    client = build_client(&next, &policy)?;
                }
            }
            current = next;
            continue;
        }
        if !response.status().is_success() {
            return Err(CoreError::remote(
                format!("图标请求 HTTP {}", response.status().as_u16()),
                response.status().is_server_error(),
            ));
        }
        let final_url = validate_asset_syntax(response.url().as_str(), &policy)?;
        ensure_same_origin(&current, &final_url)?;
        response_media_type(&response)?;
        let bytes = read_limited(response, purpose)?;
        return normalize_asset(&bytes, purpose);
    }
}

fn validate_asset_syntax(value: &str, policy: &AssetPolicy) -> CoreResult<Url> {
    if value.len() > 2_048 || value.chars().any(char::is_control) {
        return Err(CoreError::invalid("图标地址格式无效"));
    }
    let parsed = match policy {
        AssetPolicy::Production => {
            reject_explicit_port_reference(value)
                .map_err(|_| CoreError::invalid("图标地址包含显式端口"))?;
            let parsed =
                Url::parse(value.trim()).map_err(|_| CoreError::invalid("图标地址格式无效"))?;
            if parsed.scheme() != "https" || parsed.host_str().is_none() {
                return Err(CoreError::invalid("图标必须使用 HTTPS 公网地址"));
            }
            parsed
        }
        #[cfg(test)]
        AssetPolicy::Test { origin } => {
            let expected =
                Url::parse(origin).map_err(|_| CoreError::invalid("测试图标服务地址无效"))?;
            let parsed = Url::parse(value).map_err(|_| CoreError::invalid("图标地址格式无效"))?;
            if parsed.scheme() != expected.scheme()
                || parsed.host_str() != expected.host_str()
                || parsed.port_or_known_default() != expected.port_or_known_default()
            {
                return Err(CoreError::invalid("图标请求离开了测试源"));
            }
            parsed
        }
    };
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.path() == "/"
        || !parsed.path().starts_with('/')
        || parsed.path().contains('\\')
    {
        return Err(CoreError::invalid("图标地址路径不受信任"));
    }
    let path = parsed.path().to_ascii_lowercase();
    if ["%00", "%2f", "%5c"]
        .iter()
        .any(|encoded| path.contains(encoded))
    {
        return Err(CoreError::invalid("图标地址路径不受信任"));
    }
    Ok(parsed)
}

fn build_client(initial: &Url, policy: &AssetPolicy) -> CoreResult<Client> {
    let mut builder = Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25));
    if matches!(policy, AssetPolicy::Production) {
        let host = initial
            .host_str()
            .ok_or_else(|| CoreError::invalid("图标地址缺少主机名"))?;
        let addresses = if super::url::safe_asset_url(initial.as_str()).is_some() {
            Vec::new()
        } else {
            (host, 443)
                .to_socket_addrs()
                .map_err(|_| CoreError::remote("无法验证图标主机", true))?
                .collect()
        };
        if let Some(addresses) = asset_address_binding(initial, addresses)? {
            builder = builder.resolve_to_addrs(host, &addresses);
        }
    }
    builder.build().map_err(CoreError::from_reqwest)
}

fn asset_address_binding(
    initial: &Url,
    addresses: Vec<SocketAddr>,
) -> CoreResult<Option<Vec<SocketAddr>>> {
    // Reuse the driver's exact official icon origins. TLS and same-origin
    // redirects still authenticate them when a local proxy uses fake IPs.
    if super::url::safe_asset_url(initial.as_str()).is_some() {
        return Ok(None);
    }
    let ips = addresses
        .iter()
        .map(|address| address.ip())
        .collect::<Vec<_>>();
    ensure_public_addresses(&ips)?;
    Ok(Some(addresses))
}

fn ensure_public_addresses(addresses: &[IpAddr]) -> CoreResult<()> {
    if addresses.is_empty() || addresses.iter().any(|address| !is_public_ip(*address)) {
        return Err(CoreError::invalid("图标主机解析到了非公网地址"));
    }
    Ok(())
}

fn ensure_same_origin(initial: &Url, candidate: &Url) -> CoreResult<()> {
    same_origin(initial, candidate)
        .then_some(())
        .ok_or_else(|| CoreError::invalid("图标跳转离开了初始源"))
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// How one already-validated redirect hop relates to the host it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetRedirect {
    SameOrigin,
    GithubAvatarCdn,
}

/// Decide one redirect hop. A hop that stays on the current host is accepted;
/// the only accepted cross-host hop is the publisher avatar entry
/// `github.com/<owner>.png` handing off to `avatars.githubusercontent.com`.
/// Every other cross-host hop is rejected before the request is made.
fn resolve_asset_redirect(current: &Url, candidate: &Url) -> CoreResult<AssetRedirect> {
    if same_origin(current, candidate) {
        return Ok(AssetRedirect::SameOrigin);
    }
    let avatar_entry = current
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("github.com"))
        && super::url::is_github_avatar_path(current.path());
    let avatar_cdn = candidate.scheme() == "https"
        && candidate
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("avatars.githubusercontent.com"));
    if avatar_entry && avatar_cdn {
        return Ok(AssetRedirect::GithubAvatarCdn);
    }
    Err(CoreError::invalid("图标跳转离开了初始源"))
}

fn response_media_type(response: &Response) -> CoreResult<String> {
    let media_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .unwrap_or_default();
    if matches!(
        media_type.to_ascii_lowercase().as_str(),
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
    ) {
        Ok(media_type.to_owned())
    } else {
        Err(CoreError::remote("图标响应类型不受支持", false))
    }
}

fn read_limited(mut response: Response, purpose: AssetPurpose) -> CoreResult<Vec<u8>> {
    let limit = purpose.byte_limit();
    if response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > limit as u64)
    {
        return Err(CoreError::remote("图片响应超过当前用途的大小限制", false));
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CoreError::remote("读取图标响应失败", true))?;
    if bytes.len() > limit {
        return Err(CoreError::remote("图片响应超过当前用途的大小限制", false));
    }
    Ok(bytes)
}

fn normalize_asset(bytes: &[u8], purpose: AssetPurpose) -> CoreResult<LibraryAsset> {
    let mut reader = ImageReader::new(Cursor::new(bytes));
    reader = reader
        .with_guessed_format()
        .map_err(|_| CoreError::parse("图标格式无法识别"))?;
    let format = reader
        .format()
        .ok_or_else(|| CoreError::parse("图片格式无法识别"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|_| CoreError::parse("图标内容无法解码"))?;
    if matches!(purpose, AssetPurpose::Image) {
        let media_type = match format {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Gif => "image/gif",
            ImageFormat::WebP => "image/webp",
            ImageFormat::Bmp => "image/bmp",
            ImageFormat::Ico => "image/x-icon",
            _ => return Err(CoreError::parse("图片格式不受支持")),
        };
        return Ok(LibraryAsset {
            media_type,
            bytes_base64: STANDARD.encode(bytes),
        });
    }
    let image: DynamicImage = if image.width() > 256 || image.height() > 256 {
        image.resize(256, 256, FilterType::Lanczos3)
    } else {
        image
    };
    let mut output = Cursor::new(Vec::new());
    image
        .write_to(&mut output, ImageFormat::Png)
        .map_err(|_| CoreError::new("internal_error", "图标 PNG 编码失败", false))?;
    Ok(LibraryAsset {
        media_type: "image/png",
        bytes_base64: STANDARD.encode(output.into_inner()),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Cursor, Read, Write},
        net::{IpAddr, Ipv4Addr, TcpListener},
        thread,
        time::Duration,
    };

    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};

    use super::{
        ensure_public_addresses, fetch_asset_with_policy, resolve_asset_redirect,
        validate_asset_syntax, AssetPolicy, AssetPurpose, AssetRedirect, MAX_ASSET_BYTES,
    };
    use reqwest::Url;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            width,
            height,
            Rgba([37, 99, 235, 255]),
        ));
        let mut output = Cursor::new(Vec::new());
        image.write_to(&mut output, ImageFormat::Png).unwrap();
        output.into_inner()
    }

    fn read_request(stream: &mut std::net::TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = [0_u8; 2_048];
        let _ = stream.read(&mut request);
    }

    fn response(content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut output = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        output.extend_from_slice(body);
        output
    }

    #[test]
    fn public_github_asset_candidates_skip_invalid_image_then_stop_at_valid() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let valid = png(32, 32);
        let server = thread::spawn(move || {
            let mut deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut index = 0;
            while index < 3 && std::time::Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("fixture listener failed: {error}"),
                };
                read_request(&mut stream);
                let body = if index == 0 {
                    response("image/png", b"<html>not an image</html>")
                } else {
                    response("image/png", &valid)
                };
                stream.write_all(&body).unwrap();
                index += 1;
                if index == 2 {
                    deadline = std::time::Instant::now() + Duration::from_millis(400);
                }
            }
            index
        });
        let candidates = vec![
            format!("{origin}/first.png"),
            format!("{origin}/second.png"),
            format!("{origin}/must-not-be-requested.png"),
        ];
        let asset = super::fetch_public_github_candidates(
            &candidates,
            AssetPurpose::Icon,
            &AssetPolicy::Test { origin },
        )
        .expect("second candidate is a valid image");
        assert_eq!(asset.media_type, "image/png");
        assert_eq!(
            image::load_from_memory(&STANDARD.decode(asset.bytes_base64).unwrap())
                .unwrap()
                .dimensions(),
            (32, 32)
        );
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn test_asset_initial_url_rejects_untrusted_http_credentials_and_explicit_ports() {
        let policy = AssetPolicy::Production;
        for value in [
            "http://image.dmpdmp.com/image/a.png",
            "https://user@image.dmpdmp.com/image/a.png",
            "https://image.dmpdmp.com:443/image/a.png",
            "https://image.dmpdmp.com:444/image/a.png",
            "https://image.dmpdmp.com/",
        ] {
            assert!(validate_asset_syntax(value, &policy).is_err(), "{value}");
        }
    }

    #[test]
    fn test_asset_initial_url_accepts_user_configured_public_https_hosts() {
        let policy = AssetPolicy::Production;
        for value in [
            "https://cdn.example/image/a.png",
            "https://www.lanzoux.com/icon.png",
            "https://images.example.org/path/banner.webp?width=1280",
        ] {
            assert!(validate_asset_syntax(value, &policy).is_ok(), "{value}");
        }
    }

    #[test]
    fn test_asset_public_address_guard_rejects_loopback_private_and_mixed_dns() {
        for address in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            "::ffff:192.168.1.1".parse().unwrap(),
        ] {
            assert!(ensure_public_addresses(&[address]).is_err(), "{address}");
        }
        assert!(ensure_public_addresses(&[
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        ])
        .is_err());
        assert!(ensure_public_addresses(&[IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))]).is_ok());
    }

    #[test]
    fn official_image_origins_use_the_same_proxy_route_as_the_driver() {
        use std::net::SocketAddr;
        let fake = vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(198, 18, 0, 41)),
            443,
        )];
        for value in [
            "https://image.dmpdmp.com/image/ico/example.png",
            "https://images.bakstotre.com/assets/images/type/apk.gif",
        ] {
            let url = validate_asset_syntax(value, &AssetPolicy::Production).unwrap();
            assert!(super::asset_address_binding(&url, fake.clone())
                .unwrap()
                .is_none());
        }
        for value in [
            "https://image.dmpdmp.com.evil.test/image/a.png",
            "https://images.bakstotre.com/private/data.png",
            "https://cdn.example.org/image.png",
        ] {
            let url = validate_asset_syntax(value, &AssetPolicy::Production).unwrap();
            assert!(super::asset_address_binding(&url, fake.clone()).is_err());
        }
        let url = Url::parse("https://cdn.example.org/image.png").unwrap();
        assert!(super::asset_address_binding(
            &url,
            vec![SocketAddr::new("8.8.8.8".parse().unwrap(), 443)]
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn test_asset_fetch_follows_legal_same_origin_redirect_and_normalizes_png() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let body = png(512, 128);
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                read_request(&mut stream);
                if index == 0 {
                    stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /image/final.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                } else {
                    stream.write_all(&response("image/png", &body)).unwrap();
                }
            }
        });
        let result = fetch_asset_with_policy(
            &format!("{origin}/image/start.png"),
            AssetPurpose::Image,
            AssetPolicy::Test {
                origin: origin.clone(),
            },
        )
        .unwrap();
        assert_eq!(result.media_type, "image/png");
        let public = serde_json::to_value(&result).unwrap();
        assert_eq!(public.as_object().unwrap().len(), 2);
        assert!(public.get("url").is_none());
        assert!(public.get("cookie").is_none());
        let bytes = STANDARD.decode(result.bytes_base64).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!(decoded.dimensions(), (512, 128));
        server.join().unwrap();
    }

    #[test]
    fn original_image_preserves_bytes_while_icon_uses_a_thumbnail() {
        let original = png(1024, 512);
        let image = super::normalize_asset(&original, AssetPurpose::Image).unwrap();
        assert_eq!(STANDARD.decode(image.bytes_base64).unwrap(), original);
        let icon = super::normalize_asset(&original, AssetPurpose::Icon).unwrap();
        let decoded =
            image::load_from_memory(&STANDARD.decode(icon.bytes_base64).unwrap()).unwrap();
        assert_eq!(decoded.dimensions(), (256, 128));
    }

    #[test]
    fn test_asset_fetch_rejects_cross_origin_redirect_before_requesting_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let forbidden = TcpListener::bind("127.0.0.1:0").unwrap();
        forbidden.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let forbidden_url = format!(
            "http://{}/image/stolen.png",
            forbidden.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            let body = format!(
                "HTTP/1.1 302 Found\r\nLocation: {forbidden_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(body.as_bytes()).unwrap();
        });
        assert!(fetch_asset_with_policy(
            &format!("{origin}/image/start.png"),
            AssetPurpose::Icon,
            AssetPolicy::Test {
                origin: origin.clone(),
            },
        )
        .is_err());
        server.join().unwrap();
        thread::sleep(Duration::from_millis(30));
        assert!(matches!(
            forbidden.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[test]
    fn test_asset_redirect_allows_only_the_github_avatar_handoff() {
        let url = |value: &str| Url::parse(value).unwrap();

        // Same-origin hops, including a same-host path change, stay allowed.
        assert_eq!(
            resolve_asset_redirect(
                &url("https://raw.githubusercontent.com/owner/repo/HEAD/a.png"),
                &url("https://raw.githubusercontent.com/owner/repo/HEAD/b.png"),
            )
            .unwrap(),
            AssetRedirect::SameOrigin
        );
        assert_eq!(
            resolve_asset_redirect(
                &url("https://github.com/owner.png"),
                &url("https://avatars.githubusercontent.com/u/1?s=96"),
            )
            .unwrap(),
            AssetRedirect::GithubAvatarCdn
        );

        for (from, to) in [
            ("https://github.com/owner.png", "https://evil.example/u/1"),
            (
                "https://github.com/owner/repo",
                "https://avatars.githubusercontent.com/u/1",
            ),
            (
                "https://raw.githubusercontent.com/owner/repo/HEAD/a.png",
                "https://avatars.githubusercontent.com/u/1",
            ),
            (
                "https://github.com/owner.png",
                "http://avatars.githubusercontent.com/u/1",
            ),
            (
                "https://github.com/owner.png",
                "https://avatars.githubusercontent.com.evil/u/1",
            ),
        ] {
            assert!(
                resolve_asset_redirect(&url(from), &url(to)).is_err(),
                "{from} -> {to} must be rejected"
            );
        }
    }

    #[test]
    fn test_asset_fetch_rejects_oversize_bad_mime_and_bad_image() {
        let cases = [
            ("image/png", vec![0_u8; MAX_ASSET_BYTES + 1]),
            ("text/html", png(8, 8)),
            ("image/png", b"not-an-image".to_vec()),
        ];
        for (content_type, body) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                read_request(&mut stream);
                stream.write_all(&response(content_type, &body)).unwrap();
            });
            assert!(fetch_asset_with_policy(
                &format!("{origin}/image/a.png"),
                AssetPurpose::Icon,
                AssetPolicy::Test {
                    origin: origin.clone(),
                },
            )
            .is_err());
            server.join().unwrap();
        }
    }
}
