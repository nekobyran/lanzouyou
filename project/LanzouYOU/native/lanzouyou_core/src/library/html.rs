use std::collections::BTreeMap;

use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Url;
use scraper::{Html, Selector};
use serde_json::json;

use crate::error::CoreError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PageTemplate {
    #[default]
    Unknown,
    Minimal,
    Classic,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ParsedPage {
    pub title: String,
    pub publisher: String,
    pub avatar_url: String,
    pub description: String,
    pub save_url: String,
    pub listing_endpoint: String,
    pub folder_endpoint: String,
    pub search_endpoint: String,
    pub search_sign: String,
    pub fid: String,
    pub form: BTreeMap<String, String>,
    pub static_folders: Vec<StaticFolder>,
    pub template: PageTemplate,
    pub cancelled: bool,
    pub empty_hint: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParsedSingleFile {
    pub title: String,
    pub icon_url: String,
    pub size: String,
    pub time: String,
    pub description: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StaticFolder {
    pub title: String,
    pub href: String,
    pub description: String,
}

pub(crate) fn parse_page(html: &str, base_url: &Url) -> ParsedPage {
    let template = page_template(html);
    let mut listing_endpoint = capture(
        html,
        r#"url\s*[:=]\s*['\"]([^'\"]*filemoreajax\.php\?(?:file|uid)=[0-9A-Za-z_-]+[^'\"]*)['\"]"#,
    );
    let hidden_file_id = hidden_directory_file_id(html);
    if listing_endpoint.is_empty() && !hidden_file_id.is_empty() {
        listing_endpoint = format!("/filemoreajax.php?file={hidden_file_id}");
    }
    let mut form = form_values(html);
    let uid = capture(&listing_endpoint, r"[?&]uid=([^&#]+)");
    let default_lx = if uid.is_empty() { "2" } else { "1" };
    let fid = if uid.is_empty() {
        capture(&listing_endpoint, r"[?&]file=([^&#]+)")
    } else {
        form.insert("uid".to_owned(), uid);
        "1".to_owned()
    };
    form.insert("fid".to_owned(), fid.clone());
    if !hidden_file_id.is_empty() {
        form.insert("ls".to_owned(), "1".to_owned());
    }
    form.entry("lx".to_owned())
        .or_insert_with(|| default_lx.to_owned());
    form.entry("rep".to_owned())
        .or_insert_with(|| "0".to_owned());
    form.entry("up".to_owned())
        .or_insert_with(|| "1".to_owned());
    form.entry("vip".to_owned())
        .or_insert_with(|| "0".to_owned());

    let html_title = strip(&capture(html, r"(?is)<title[^>]*>(.*?)</title>"));
    let title = clean_share_title(&first_non_empty(&[
        strip(&div_inner_by_class(html, "user-title")),
        strip(&div_inner_by_class(html, "folder-title")),
        strip(&div_inner_by_id(html, "filenajax")),
        strip(&capture(
            html,
            r#"(?is)<meta[^>]+(?:property|name)=['\"](?:og:title|twitter:title)['\"][^>]+content=['\"]([^'\"]+)"#,
        )),
        html_title,
    ]));
    let publisher = clean_share_publisher(&first_non_empty(&[
        strip(&div_inner_by_class(html, "user-name")),
        strip(&capture(
            html,
            r#"(?is)class=['\"][^'\"]*passwddiv-user[^'\"]*['\"][^>]*>.*?<span[^>]*>(.*?)</span>"#,
        )),
        strip(&capture(
            html,
            r#"(?is)<meta[^>]+name=['\"]author['\"][^>]+content=['\"]([^'\"]+)"#,
        )),
        // Real user block fallback for templates whose name is not a
        // `user-name` element (for example `user-info` around a bare span).
        user_block_publisher(html),
    ]));
    let avatar_url = publisher_avatar_url(html);
    let description = clean_share_description(&first_non_empty(&[
        description_block(&div_inner_by_class(html, "user-radio"), base_url),
        description_block(&div_inner_by_class(html, "infos"), base_url),
        description_block(&div_inner_by_class(html, "folder-des"), base_url),
        description_block(&div_inner_by_class(html, "user-des"), base_url),
        description_block(&div_inner_by_class(html, "share-description"), base_url),
        description_block(&div_inner_by_class(html, "file-des"), base_url),
        description_text(&div_inner_by_id(html, "info")),
        description_text(&capture(
            html,
            r#"(?is)<meta[^>]+(?:name|property)=['\"](?:description|og:description|twitter:description)['\"][^>]+content=['\"]([^'\"]*)"#,
        )),
    ]));
    let save_url = first_non_empty(&[
        capture(
            html,
            r#"(?is)<div[^>]+id=['\"]save['\"][^>]*>\s*<a[^>]+href=['\"]([^'\"]+)"#,
        ),
        capture(
            html,
            r#"(?is)<a[^>]+href=['\"](https://api[.]ilanzou[.]com/unproved/pd/url[^'\"]*)"#,
        ),
    ]);
    let folder_endpoint = capture(
        html,
        r#"url\s*[:=]\s*['\"]([^'\"]*foldermoreajax\.php\?file=\d+[^'\"]*)['\"]"#,
    );
    let search_endpoint = capture(
        html,
        r#"url\s*[:=]\s*['\"]([^'\"]*/search/s\.php\?file=\d+[^'\"]*)['\"]"#,
    );
    let search_sign = capture(html, r#"['\"]sign['\"]\s*:\s*['\"]([^'\"]+)['\"]"#);

    let empty_hint = directory_empty_hint(html, !listing_endpoint.is_empty());
    ParsedPage {
        title,
        publisher,
        avatar_url,
        description,
        save_url,
        listing_endpoint,
        folder_endpoint,
        search_endpoint,
        search_sign,
        fid,
        form,
        static_folders: parse_static_folders(html),
        template,
        cancelled: is_cancelled_share_with_template(html, template),
        empty_hint,
    }
}

pub(crate) fn page_template(html: &str) -> PageTemplate {
    let value = html.to_ascii_lowercase();
    let minimal = value.contains("/assets/share/folder2.css")
        && (value.contains("/assets/share/folder3.css")
            || value.contains("/assets/share/folder4.css"))
        && value.contains("user-top")
        && value.contains("fileview");
    if minimal {
        return PageTemplate::Minimal;
    }
    let has_info = value.contains("id=\"info\"") || value.contains("id='info'");
    let classic = value.contains("/assets/img/t0.css")
        && (value.contains("/assets/share/folder6.css")
            || value.contains("/assets/share/folder8.css")
            || value.contains("/assets/share/folder9.css"))
        && has_info;
    if classic {
        PageTemplate::Classic
    } else {
        PageTemplate::Unknown
    }
}

#[cfg(test)]
pub(crate) fn is_cancelled_share(html: &str) -> bool {
    is_cancelled_share_with_template(html, page_template(html))
}

fn is_cancelled_share_with_template(html: &str, template: PageTemplate) -> bool {
    if html.contains("filemoreajax.php") || template != PageTemplate::Unknown {
        return false;
    }
    let compact = strip(html)
        .split_whitespace()
        .collect::<String>()
        .replace(['，', ','], "");
    [
        "分享已取消",
        "文件取消分享",
        "文件已取消分享",
        "已被取消分享",
        "文件不存在或已删除",
    ]
    .iter()
    .any(|marker| compact.contains(marker))
        || compact.contains("来晚") && compact.contains("取消分享")
}

/// Aliyun WAF / slider shells are verification requests, not unparsable share pages.
///
/// Mirrors the Android `isWafChallengePage` marker set. The ACW `arg1` auto-solve still runs
/// first inside the transport, so a page that reaches this check is a genuine user challenge.
pub(crate) fn is_verification_challenge(html: &str) -> bool {
    let lowercase = html.to_ascii_lowercase();
    const MARKERS: [&str; 8] = [
        "aliyun_waf",
        "http_auto_ratelimit",
        "acw_sc__v2",
        "captchav2",
        "请完成以下操作，验证您是真人",
        "verify that you are a real person",
        "nc_1_n1z",
        "nocaptcha",
    ];
    if MARKERS.iter().any(|marker| lowercase.contains(marker)) {
        return true;
    }
    lowercase.contains("slider")
        && ["captcha", "waf", "verify"]
            .iter()
            .any(|marker| lowercase.contains(marker))
}

/// Shared `verification_required` error carrying the page the user must open.
pub(crate) fn verification_required_error(url: &str) -> CoreError {
    CoreError::new("verification_required", "需要完成滑动验证", false)
        .with_details(json!({ "url": url }))
}

static DIRECTORY_EMPTY_MESSAGE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|\s)(?:没有了|没有更多(?:文件|内容)?|暂无(?:文件|内容)?|无(?:更多)?文件|没有(?:任何)?(?:文件|内容)|暂无(?:任何)?(?:文件|内容)|no\s*files?|no\s*more(?:\s*files?)?|empty)(?:\s|$|[。，、；;,.!！])|(?:文件夹|目录)(?:下|内|里)?(?:暂时?)?(?:为空|是空的|没有(?:任何)?(?:文件|内容)|暂无(?:任何)?(?:文件|内容))|(?:空的?|空)(?:文件夹|目录)")
        .expect("valid empty directory message pattern")
});

/// Plus 2.2.4 empty-directory wording. Password hints are handled by the
/// caller and must never be accepted as an empty-directory proof.
pub(crate) fn is_empty_directory_message(message: &str) -> bool {
    let normalized = message
        .replace(['\u{3000}', '\t', '\r', '\n'], " ");
    DIRECTORY_EMPTY_MESSAGE.is_match(&normalized)
}

fn directory_empty_hint(html: &str, has_listing_endpoint: bool) -> bool {
    if !has_listing_endpoint {
        return false;
    }
    let without_scripts = Regex::new(r"(?is)<(?:script|style)\b[^>]*>.*?</(?:script|style)>")
        .map(|regex| regex.replace_all(html, " ").into_owned())
        .unwrap_or_else(|_| html.to_owned());
    let visible = strip(&without_scripts).to_ascii_lowercase();
    let compact = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    is_empty_directory_message(&compact)
}

fn hidden_directory_file_id(html: &str) -> String {
    capture(html, r"(?is)>\s*folder([0-9]{2,})ufolder[0-9A-Za-z_-]*ip")
}

pub(crate) fn parse_file_description(html: &str, base_url: &Url) -> String {
    let mut value = first_non_empty(&[
        description_block(&div_inner_by_class(html, "appdes"), base_url),
        description_block(&div_inner_by_class(html, "file-des"), base_url),
        description_block(&div_inner_by_class(html, "n_box_des"), base_url),
        description_block(&div_inner_by_class(html, "n_file_info"), base_url),
        description_block(&div_inner_by_class(html, "fileinfo"), base_url),
    ]);
    if value.is_empty() {
        let legacy =
            Regex::new(r"(?is)文件描述\s*[:：]\s*</span\s*>\s*(?:<br\s*/?>\s*)+(.*?)</td\s*>")
                .unwrap();
        if let Some(block) = legacy.captures(html).and_then(|captures| captures.get(1)) {
            value = description_block(block.as_str(), base_url);
        }
    }
    if value.is_empty() {
        value = description_text(&div_inner_by_id(html, "info"));
    }
    if value.is_empty() {
        value = description_text(&capture(
            html,
            r#"(?is)<meta[^>]+(?:name|property)=['\"](?:description|og:description|twitter:description)['\"][^>]+content=['\"]([^'\"]*)"#,
        ));
    }
    let value = Regex::new(r"^(?:文件)?(?:描述|简介)\s*[:：]\s*")
        .unwrap()
        .replace(&value, "")
        .trim()
        .to_owned();
    if value == "蓝奏云"
        || Regex::new(r"^(?:文件)?大小\s*[:：]")
            .unwrap()
            .is_match(&value)
        || Regex::new(r"(?is)文件大小\s*[:：].*上传时间")
            .unwrap()
            .is_match(&value)
    {
        String::new()
    } else {
        value
    }
}

fn description_block(block: &str, base_url: &Url) -> String {
    if block.is_empty() {
        return String::new();
    }
    let anchors = Regex::new(r"(?is)<a\b[^>]*>.*?</a\s*>").unwrap();
    let selector = Selector::parse("a").unwrap();
    let mut rendered = String::new();
    let mut cursor = 0;
    for link in anchors.find_iter(block) {
        rendered.push_str(&description_text(&block[cursor..link.start()]));
        let fragment = Html::parse_fragment(link.as_str());
        if let Some(anchor) = fragment.select(&selector).next() {
            let label = description_text(&anchor.inner_html()).trim().to_owned();
            let href = anchor.value().attr("href").unwrap_or("").trim();
            let target = if href.is_empty() || href.starts_with('#') {
                String::new()
            } else {
                base_url
                    .join(href)
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https"))
                    .map(|url| url.to_string())
                    .unwrap_or_default()
            };
            if target.is_empty() || label.contains(&target) {
                rendered.push_str(&label);
            } else if label.is_empty() {
                rendered.push_str(&target);
            } else {
                rendered.push_str(&label);
                rendered.push(' ');
                rendered.push_str(&target);
            }
        }
        cursor = link.end();
    }
    rendered.push_str(&description_text(&block[cursor..]));
    rendered.trim().to_owned()
}

fn description_text(fragment: &str) -> String {
    let breaks = Regex::new(r"(?is)<br\s*/?>")
        .unwrap()
        .replace_all(fragment, "\n");
    Html::parse_fragment(&breaks)
        .root_element()
        .text()
        .collect::<String>()
}

/// Detects and parses a public single-file share by its rendered contract.
///
/// `/s/...` is also used by directory shares, so path-based classification is
/// incorrect. Keep this aligned with the content markers used by LanzouPlus:
/// download transfer links, the mobile iframe, or a current file layout.
pub(crate) fn parse_single_file_page(html: &str, base_url: &Url) -> Option<ParsedSingleFile> {
    if html.trim().is_empty()
        || Regex::new(r"(?i)filemoreajax\.php")
            .ok()
            .is_some_and(|pattern| pattern.is_match(html))
    {
        return None;
    }

    let html_title = strip(&capture(html, r"(?is)<title[^>]*>(.*?)</title>"));
    let meta_description = strip(&capture(
        html,
        r#"(?is)<meta[^>]+name=['\"]description['\"][^>]+content=['\"]([^'\"]*)"#,
    ));
    let explicit_marker = [
        r#"(?is)id=['\"]downurl['\"][^>]*href=['\"][^'\"]+"#,
        r#"(?is)<iframe[^>]+src=['\"][^'\"]*/fn\?[^'\"]+"#,
        r#"(?is)class=['\"][^'\"]*\bappfile\b[^'\"]*['\"]"#,
        r#"(?is)id=['\"]filenajax['\"]"#,
    ]
    .iter()
    .any(|pattern| {
        Regex::new(pattern)
            .ok()
            .is_some_and(|pattern| pattern.is_match(html))
    });
    let title_and_size_marker = Regex::new(r"(?is)^.+?\s*-\s*(?:蓝奏云|lanzou)\s*$")
        .ok()
        .is_some_and(|pattern| pattern.is_match(&html_title))
        && (meta_description.contains("文件大小") || meta_description.contains("大小："));
    if !explicit_marker && !title_and_size_marker {
        return None;
    }

    let raw_title = first_non_empty(&[
        strip(&div_inner_by_class(html, "appname")),
        strip(&div_inner_by_id(html, "filenajax")),
        html_title,
    ]);
    let title = Regex::new(r"(?i)[\s_-]*(?:蓝奏云|lanzou).*$")
        .map(|pattern| pattern.replace(&raw_title, "").trim().to_owned())
        .unwrap_or(raw_title);
    let icon_url = first_non_empty(&[
        capture(
            html,
            r#"(?is)<meta[^>]+(?:property|name)=['\"](?:og:image|twitter:image)['\"][^>]+content=['\"]([^'\"]+)"#,
        ),
        capture(
            html,
            r#"(?is)<img[^>]+class=['\"][^'\"]*(?:appico|file-ico|n_file_ico)[^'\"]*['\"][^>]+src=['\"]([^'\"]+)"#,
        ),
        capture(
            html,
            r#"(?is)<img[^>]+src=['\"]([^'\"]+)['\"][^>]+class=['\"][^'\"]*(?:appico|file-ico|n_file_ico)"#,
        ),
        capture(
            html,
            r#"(?is)class=['\"][^'\"]*appico[^'\"]*['\"][^>]+style=['\"][^'\"]*background\s*:\s*url\(([^)]+)\)"#,
        ),
    ])
    .replace("\\/", "/")
    .trim_matches(['\'', '"'])
    .to_owned();
    let size = strip(&first_non_empty(&[
        capture(
            html,
            r#"(?is)(?:文件)?大小\s*[：:]?\s*</?[^>]*>\s*([^<\r\n]+)"#,
        ),
        capture(
            html,
            r#"(?is)class=['\"][^'\"]*(?:filesize|n_filesize)[^'\"]*['\"][^>]*>(.*?)</"#,
        ),
        capture(
            html,
            r#"(?is)<meta[^>]+name=['\"]description['\"][^>]+content=['\"][^'\"]*(?:文件)?大小\s*[:：]\s*([^'\"]+)"#,
        ),
    ]));
    let time = capture(html, r"((?:19|20)\d{2}[-/.]\d{1,2}[-/.]\d{1,2})").replace(['/', '.'], "-");

    Some(ParsedSingleFile {
        title: if title.is_empty() {
            "未命名软件".to_owned()
        } else {
            title
        },
        icon_url,
        size,
        time,
        description: parse_file_description(html, base_url),
    })
}

pub(crate) fn capture(input: &str, pattern: &str) -> String {
    Regex::new(pattern)
        .ok()
        .and_then(|regex| regex.captures(input))
        .and_then(|captures| {
            captures
                .get(1)
                .map(|value| value.as_str().trim().to_owned())
        })
        .map(|value| unescape(&value))
        .unwrap_or_default()
}

pub(crate) fn strip(value: &str) -> String {
    let breaks = Regex::new(r"(?is)<br\s*/?>")
        .map(|regex| regex.replace_all(value, "\n").into_owned())
        .unwrap_or_else(|_| value.to_owned());
    let tags = Regex::new(r"(?is)<[^>]+>")
        .map(|regex| regex.replace_all(&breaks, "").into_owned())
        .unwrap_or(breaks);
    unescape(tags.trim())
}

pub(crate) fn div_inner_by_class(html: &str, class_name: &str) -> String {
    let Ok(opener) = Regex::new(&format!(
        r#"(?is)<div[^>]*class=['\"][^'\"]*\b{}\b[^'\"]*['\"][^>]*>"#,
        regex::escape(class_name)
    )) else {
        return String::new();
    };
    let Some(opening) = opener.find(html) else {
        return String::new();
    };
    balanced_div_inner(html, opening.end())
}

fn div_inner_by_id(html: &str, id: &str) -> String {
    let Ok(opener) = Regex::new(&format!(
        r#"(?is)<div[^>]*\bid=['\"]{}['\"][^>]*>"#,
        regex::escape(id)
    )) else {
        return String::new();
    };
    let Some(opening) = opener.find(html) else {
        return String::new();
    };
    balanced_div_inner(html, opening.end())
}

fn clean_share_title(value: &str) -> String {
    let value = value.trim();
    Regex::new(r"(?i)\s*[-_|]\s*(?:蓝奏云|lanzou)\s*$")
        .map(|regex| regex.replace(value, "").trim().to_owned())
        .unwrap_or_else(|_| value.to_owned())
}

fn clean_share_publisher(value: &str) -> String {
    let without_suffix = Regex::new(r"(?:的)?分享文件.*$")
        .map(|regex| regex.replace(value.trim(), "").into_owned())
        .unwrap_or_else(|_| value.trim().to_owned());
    without_suffix.trim_start_matches("获取").trim().to_owned()
}

/// Publisher avatars must come from a real user/avatar element. Software icons,
/// side-wide favicons and `.ico` file icons are never a person, so they are
/// dropped instead of being shown as the publisher's face.
fn sanitize_publisher_avatar(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    let lowercase = value.to_ascii_lowercase();
    if lowercase.contains("favicon")
        || lowercase.ends_with(".ico")
        || lowercase.contains("/image/ico/")
        || lowercase.contains("/assets/images/type/")
    {
        return String::new();
    }
    value.to_owned()
}

/// Resolves the publisher avatar only from a real user/avatar context.
///
/// Mirrors the current Java `sharePageAvatar` source order (user-ico background,
/// user-ico image, nested `user-ico`/`passwddiv-userico`, user-avatar CSS rule,
/// `userIco` JS value). Software icon classes (`appico`, `file-ico`, generic
/// `ico`) and page-level `og:image`/favicon are deliberately excluded: they are
/// the software or the site, never the person who shared it.
fn publisher_avatar_url(html: &str) -> String {
    let candidates = [
        // User avatar background declared inline on a real avatar element.
        r#"(?is)class=['\"][^'\"]*(?:user-ico-img|passwddiv-userico-img|user-avatar|user-photo)[^'\"]*['\"][^>]*style=['\"][^'\"]*background(?:-image)?\s*:\s*url\(\s*['\"]?([^)'\"\s]+)"#,
        // Avatar <img> whose own class names it as a user avatar.
        r#"(?is)<img[^>]+class=['\"][^'\"]*(?:user-ico|user-img|userpic|user-photo|user-avatar|user-face)[^'\"]*['\"][^>]+(?:src|data-src|data-original|data-lazy-src)=['\"]([^'\"]+)"#,
        // Same, with the class after the source attribute.
        r#"(?is)<img[^>]+(?:src|data-src|data-original|data-lazy-src)=['\"]([^'\"]+)['\"][^>]+class=['\"][^'\"]*(?:user-ico|user-img|userpic|user-photo|user-avatar|user-face)[^'\"]*['\"]"#,
        // Avatar <img> named by alt/title wording instead of a class. Written
        // without lookahead so the Rust regex engine can actually compile it.
        r#"(?is)<img[^>]+(?:src|data-src|data-original|data-lazy-src)=['\"]([^'\"]+)[^>]*(?:alt|title)=['\"][^'\"]*(?:头像|发布者|user|avatar|face)[^'\"]*['\"]"#,
        r#"(?is)<img[^>]+(?:alt|title)=['\"][^'\"]*(?:头像|发布者|user|avatar|face)[^'\"]*['\"][^>]*(?:src|data-src|data-original|data-lazy-src)=['\"]([^'\"]+)"#,
        // Stylesheet rule whose class is a user avatar identity. The class list
        // is anchored on `user`/`avatar`/`face`; generic `ico`/file-icon classes
        // are never read as a person.
        r#"(?is)(?:\.|#)[A-Za-z0-9_-]*(?:user-ico-img|passwddiv-userico-img|user-avatar|user-photo|userpic|user-face|avatar-face)[A-Za-z0-9_-]*\s*\{[^}]*background(?:-image)?\s*:\s*url\(\s*['\"]?([^)'\"\s]+)"#,
        r#"(?is)(?:\.|#)(?:avatar|face)[A-Za-z0-9_-]*\s*\{[^}]*background(?:-image)?\s*:\s*url\(\s*['\"]?([^)'\"\s]+)"#,
        // Scripted avatar assignment used by the current templates. Mirrors the
        // Java `userIco|userAvatar|userFace` set only, so a generic rename of a
        // software field can never be read as the publisher's avatar.
        r#"(?is)user(?:_?ico|_?avatar|_?face)\s*[:=]\s*['\"]([^'\"]+)['\"]"#,
    ];
    for pattern in candidates {
        let raw = capture(html, pattern).replace("\\/", "/");
        let raw = raw.trim_matches(['\'', '"']);
        let avatar = sanitize_publisher_avatar(raw);
        if !avatar.is_empty() {
            return avatar;
        }
    }
    let avatar = user_block_avatar_url(html);
    sanitize_publisher_avatar(avatar.trim_matches(['\'', '"']))
}

/// Resolves an avatar `<img>` that lives *inside* a real user/avatar block.
///
/// Uses the DOM so the lookup stays in the element's own subtree. A regex
/// `.*?` would happily run past the closed `</div>` and grab an unrelated
/// software `<img>`, which is exactly the publishing bug this guards against.
fn user_block_avatar_url(html: &str) -> String {
    let Ok(block_selector) = Selector::parse(
        "div[class*='user-ico'], div[class*='passwddiv-userico'], div[class*='user-info'], \
         div[class*='user-avatar'], div[class*='user-face'], span[class*='user-ico'], \
         span[class*='passwddiv-userico'], span[class*='user-info'], span[class*='user-avatar'], \
         section[class*='user-info'], section[class*='user-avatar']",
    ) else {
        return String::new();
    };
    let Ok(image_selector) = Selector::parse("img") else {
        return String::new();
    };
    let document = Html::parse_document(html);
    for block in document.select(&block_selector) {
        for image in block.select(&image_selector) {
            for key in ["src", "data-src", "data-original", "data-lazy-src"] {
                if let Some(value) = image.value().attr(key) {
                    let value = unescape(value).replace("\\/", "/");
                    let value = value.trim().trim_matches(['\'', '"']).to_owned();
                    if !value.is_empty() {
                        return value;
                    }
                }
            }
        }
    }
    String::new()
}

/// Resolves the publisher name from a real user block.
///
/// The name element is not fixed across templates: the current one wraps the
/// author in `user-name`, an older one wraps it in `user-info` or
/// `passwddiv-user`. Reads the block's own text through the DOM, so a following
/// software title can never be mistaken for the author, and strips the
/// `的分享文件`-style suffix the same way the named element path does.
fn user_block_publisher(html: &str) -> String {
    let Ok(block_selector) = Selector::parse(
        "div[class*='user-info'], div[class*='passwddiv-user'], span[class*='user-info'], \
         section[class*='user-info'], div[class*='user-name'], span[class*='user-name']",
    ) else {
        return String::new();
    };
    let document = Html::parse_document(html);
    for block in document.select(&block_selector) {
        let text = block.text().collect::<Vec<_>>().join(" ");
        let cleaned = clean_share_publisher(&strip(&text));
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    String::new()
}

fn clean_share_description(value: &str) -> String {
    let mut value = value.trim().to_owned();
    if let Ok(prefix) = Regex::new(r"^(?:文件|目录)?(?:描述|简介)\s*[：:]\s*") {
        value = prefix.replace(&value, "").trim().to_owned();
    }
    let size_only =
        Regex::new(r"(?s)^(?:文件)?大小\s*[：:].*").is_ok_and(|regex| regex.is_match(&value));
    let size_and_time = Regex::new(r"(?is).*文件大小\s*[:：].*上传时间.*")
        .is_ok_and(|regex| regex.is_match(&value));
    if value == "蓝奏云" || size_only || size_and_time {
        String::new()
    } else {
        value
    }
}

fn parse_static_folders(html: &str) -> Vec<StaticFolder> {
    let Some(block_start) = Regex::new(r#"(?is)<div[^>]*\bid=['\"]folder['\"][^>]*>"#)
        .ok()
        .and_then(|regex| regex.find(html))
    else {
        return Vec::new();
    };
    let block = balanced_div_inner(html, block_start.end());
    let Ok(openers) =
        Regex::new(r#"(?is)<div[^>]*class=['\"][^'\"]*\bmbxfolder\b[^'\"]*['\"][^>]*>"#)
    else {
        return Vec::new();
    };
    let mut folders = Vec::new();
    for opening in openers.find_iter(&block) {
        let inner = balanced_div_inner(&block, opening.end());
        let href = capture(&inner, r#"(?is)<a[^>]+href=['\"]([^'\"]+)"#);
        let filename = div_inner_by_class(&inner, "filename");
        let description = strip(&div_inner_by_class(&filename, "filesize"));
        let mut title = capture(&filename, r"(?is)^\s*([^<]+)");
        if title.is_empty() {
            title = strip(&filename).replace(&description, "").trim().to_owned();
        }
        if !href.is_empty() && !title.is_empty() {
            folders.push(StaticFolder {
                title,
                href,
                description,
            });
        }
    }
    folders
}

fn balanced_div_inner(html: &str, content_start: usize) -> String {
    let Ok(tags) = Regex::new(r"(?is)</?div\b[^>]*>") else {
        return String::new();
    };
    let mut depth = 1usize;
    for tag in tags.find_iter(&html[content_start..]) {
        if tag.as_str().trim_start().starts_with("</") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return html[content_start..content_start + tag.start()].to_owned();
            }
        } else {
            depth += 1;
        }
    }
    String::new()
}

fn form_values(html: &str) -> BTreeMap<String, String> {
    let mut variables = BTreeMap::new();
    if let Ok(regex) =
        Regex::new(r#"(?:var\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*['\"]([^'\"]*)['\"]"#)
    {
        for captures in regex.captures_iter(html) {
            if let (Some(key), Some(value)) = (captures.get(1), captures.get(2)) {
                variables.insert(key.as_str().to_owned(), unescape(value.as_str()));
            }
        }
    }
    let mut output = BTreeMap::new();
    for key in [
        "lx",
        "uid",
        "puid",
        "rep",
        "t",
        "k",
        "up",
        "webfoldersign",
        "ls",
        "vip",
    ] {
        let pattern = format!(
            r#"['\"]{}['\"]\s*:\s*(?:['\"]([^'\"]*)['\"]|([A-Za-z_][A-Za-z0-9_]*))"#,
            regex::escape(key)
        );
        let Some(captures) = Regex::new(&pattern)
            .ok()
            .and_then(|regex| regex.captures(html))
        else {
            continue;
        };
        let value = captures
            .get(1)
            .map(|value| unescape(value.as_str()))
            .or_else(|| {
                captures
                    .get(2)
                    .and_then(|name| variables.get(name.as_str()).cloned())
            })
            .unwrap_or_default();
        output.insert(key.to_owned(), value);
    }
    output
}

fn first_non_empty(values: &[String]) -> String {
    values
        .iter()
        .find(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_page_url() -> Url {
        Url::parse("https://relay.example.net/s/folder").unwrap()
    }

    #[test]
    fn test_parse_page_description_keeps_directory_links_after_redirect() {
        let base = Url::parse("https://relay.example.net/redirect/deep/folder").unwrap();
        for class in [
            "user-radio",
            "infos",
            "folder-des",
            "user-des",
            "share-description",
            "file-des",
        ] {
            let html = format!(
                r#"<div class="{class}">目录简介：工具&amp;配置<br><a href="../docs/readme?x=1&amp;y=2">使用指南</a></div>
                <div id="info">次选<a href="/save">保存</a></div>
                <meta name="description" content="元数据">"#
            );
            let page = parse_page(&html, &base);
            assert_eq!(
                page.description,
                "工具&配置\n使用指南 https://relay.example.net/redirect/docs/readme?x=1&y=2",
                "container: {class}"
            );
        }
        let fallback = parse_page(
            r#"<div id="info">备用<a href="/save">可见字</a></div>"#,
            &base,
        );
        assert_eq!(fallback.description, "备用可见字");
    }

    #[test]
    fn test_parse_page_reads_metadata_endpoints_and_form() {
        let html = r#"
        <title>回退标题</title><div class="user-title">软件库合集</div>
        <div class="user-name">发布者<span>的分享文件</span></div>
        <div class="user-radio">第一行<br>第二行</div>
        <div id="save"><a href="https://www.ilanzou.com/save">保存</a></div>
        <script>var token='abc'; var pwd; url:'/filemoreajax.php?file=9';
        const folder={url:'/foldermoreajax.php?file=9'};
        const search={url:'/search/s.php?file=9','sign':'sig','t':token,'uid':'7'};</script>"#;
        let page = parse_page(html, &test_page_url());
        assert_eq!(page.title, "软件库合集");
        assert_eq!(page.publisher, "发布者");
        assert_eq!(page.description, "第一行\n第二行");
        assert_eq!(page.fid, "9");
        assert_eq!(page.form.get("t").map(String::as_str), Some("abc"));
        assert_eq!(page.search_sign, "sig");
    }

    #[test]
    fn test_parse_page_uid_directory_endpoint_form() {
        for (uid, explicit_lx, expected_lx) in
            [("123456", "", "1"), ("abc_123-Z", "'lx':'4',", "4")]
        {
            let endpoint = format!("/filemoreajax.php?uid={uid}");
            let html = format!("<script>url:'{endpoint}',data:{{{explicit_lx}}}</script>");
            let page = parse_page(&html, &test_page_url());
            assert_eq!(page.listing_endpoint, endpoint);
            assert_eq!(page.form.get("uid").map(String::as_str), Some(uid));
            assert_eq!(page.form.get("fid").map(String::as_str), Some("1"));
            assert_eq!(page.form.get("lx").map(String::as_str), Some(expected_lx));
        }
    }

    #[test]
    fn test_parse_page_reads_classic_metadata_fallbacks_without_listing_work() {
        let html = r#"
        <title>标题回退 - 蓝奏云</title>
        <div class="folder-title">经典软件库_蓝奏云</div>
        <div class="passwddiv-user"><span>经典发布者的分享文件</span></div>
        <meta property="og:image" content="https://image.dmpdmp.com/image/ico/classic.png">
        <div class="folder-des">文件简介：经典页说明</div>
        <a href="https://api.ilanzou.com/unproved/pd/url?id=1">保存</a>
        "#;
        let page = parse_page(html, &test_page_url());
        assert_eq!(page.title, "经典软件库");
        assert_eq!(page.publisher, "经典发布者");
        // og:image points at a software ico, never at the publisher's avatar.
        assert_eq!(page.avatar_url, "");
        assert_eq!(page.description, "经典页说明");
        assert!(page
            .save_url
            .starts_with("https://api.ilanzou.com/unproved/pd/url"));
    }

    #[test]
    fn test_parse_page_keeps_real_user_avatar_from_user_ico_block() {
        let html = r#"
        <div class="user-top">
        <div class="user-ico">
        <div class="user-ico-img" style="background:url(https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg?x-oss-process=image/auto-orient,1/resize,m_fill,w_100,h_100/format,png);background-size:100%;"></div>
        <div class="user-ico-div"><div class="user-ico-div-1"></div></div>
        </div>
        <div class="user-name">nekobyran<span class="user-name-txt">分享文件</span></div>
        </div>
        <div class="appico" style="background:url(https://image.dmpdmp.com/image/ico/2026/02/25/275835558-17.png);background-size:100%;"></div>
        "#;
        let page = parse_page(html, &test_page_url());
        assert_eq!(page.publisher, "nekobyran");
        assert_eq!(
            page.avatar_url,
            "https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg?x-oss-process=image/auto-orient,1/resize,m_fill,w_100,h_100/format,png"
        );
    }

    #[test]
    fn test_parse_page_keeps_real_user_avatar_from_passwddiv_userico_block() {
        let html = r#"
        <div class="passwddiv-userico"><div class="passwddiv-userico-img" style="background:url(https://image.dmpdmp.com/image/userimg/202501/27/212901-67.jpg?x-oss-process=image/auto-orient,1/resize,m_fill,w_100,h_100/format,png);background-size:100%;"></div></div>
        <div class="passwddiv-user">获取<span>nekobyran</span>的文件</div>
        "#;
        let page = parse_page(html, &test_page_url());
        assert_eq!(page.publisher, "nekobyran");
        assert_eq!(
            page.avatar_url,
            "https://image.dmpdmp.com/image/userimg/202501/27/212901-67.jpg?x-oss-process=image/auto-orient,1/resize,m_fill,w_100,h_100/format,png"
        );
    }

    #[test]
    fn test_parse_page_never_uses_software_icon_or_favicon_as_publisher_avatar() {
        // Software icon only: the page-level og:image is the app icon, and the
        // visible appico element is the software, not the publisher.
        let software_only = r#"
        <meta property="og:image" content="https://image.dmpdmp.com/image/ico/2026/02/25/275835558-17.png">
        <link rel="shortcut icon" href="https://images.bakstotre.com/assets/favicon.ico">
        <div class="appico" style="background:url(https://image.dmpdmp.com/image/ico/2026/02/25/275835558-17.png);background-size:100%;"></div>
        <div class="appname">软件库优化版.apk</div>
        "#;
        let page = parse_page(software_only, &test_page_url());
        assert_eq!(page.avatar_url, "");

        // CSS icon decoy: generic `ico` / `file-ico` rules must not be read as
        // an avatar even though they carry a background url.
        let css_decoy = r#"
        <style>.ico{background:url(https://image.dmpdmp.com/image/ico/favicon-decoy.ico);}
        .file-ico{background:url(https://image.dmpdmp.com/image/ico/soft.png);}
        .avatar{background:url(https://image.dmpdmp.com/image/ico/soft-avatar-decoy.png);}
        .n_file_ico{background:url(https://image.dmpdmp.com/image/ico/soft2.png);}</style>
        <div class="user-name">nekobyran</div>
        "#;
        let page = parse_page(css_decoy, &test_page_url());
        assert_eq!(page.publisher, "nekobyran");
        assert_eq!(page.avatar_url, "");
    }

    #[test]
    fn test_parse_page_css_avatar_rule_ignores_file_icon_classes() {
        // A file/app icon CSS rule must not win even when it comes first: only
        // the explicit user avatar class is a person.
        let html = r#"
        <style>
        .file-ico{background:url(https://image.dmpdmp.com/image/ico/soft.png);}
        .user-avatar{background:url(https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg);}
        </style>
        <div class="user-name">nekobyran</div>
        "#;
        let page = parse_page(html, &test_page_url());
        assert_eq!(page.publisher, "nekobyran");
        assert_eq!(
            page.avatar_url,
            "https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg"
        );
    }

    #[test]
    fn test_parse_page_file_css_icon_without_avatar_stays_empty() {
        let html = r#"
        <style>.file-ico{background:url(https://image.dmpdmp.com/image/ico/soft.png);}</style>
        <div class="appname">软件库优化版.apk</div>
        <div class="user-name">nekobyran</div>
        "#;
        let page = parse_page(html, &test_page_url());
        assert_eq!(page.publisher, "nekobyran");
        assert_eq!(page.avatar_url, "");
    }

    #[test]
    fn test_parse_page_user_info_block_img_must_be_inside_the_block() {
        // The `user-info` block holds a name only. The software `<img>` after the
        // closed block must never be borrowed as the publisher avatar.
        let outside = r#"
        <div class="user-info"><span>nekobyran</span></div>
        <img src="https://cdn.example/software.png" class="appico">
        "#;
        let page = parse_page(outside, &test_page_url());
        assert_eq!(page.publisher, "nekobyran");
        assert_eq!(page.avatar_url, "");
    }

    #[test]
    fn test_parse_page_user_info_block_reads_its_own_inner_img() {
        let inside = r#"
        <div class="user-info"><span>nekobyran</span>
        <img src="https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg"></div>
        "#;
        let page = parse_page(inside, &test_page_url());
        assert_eq!(page.publisher, "nekobyran");
        assert_eq!(
            page.avatar_url,
            "https://image.dmpdmp.com/image/userimg/202508/16/4338868-43.jpg"
        );
    }

    #[test]
    fn test_parse_page_synthesizes_endpoint_from_hidden_folder_shell() {
        let html = r#"<div class="off"></div><div style="display:none ">folder10575347ufolderb00hq039ahip171.115.15.44</div>"#;
        let page = parse_page(html, &test_page_url());
        assert_eq!(page.listing_endpoint, "/filemoreajax.php?file=10575347");
        assert_eq!(page.fid, "10575347");
        assert_eq!(page.form.get("ls").map(String::as_str), Some("1"));
    }

    #[test]
    fn test_parse_page_reads_nested_static_folders() {
        let html = r#"<div id="folder"><div class="mbx mbxfolder"><a href="/b2"><div class="filename">工具合集<div class="filesize">精选</div></div></a></div></div>"#;
        let folders = parse_page(html, &test_page_url()).static_folders;
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].title, "工具合集");
        assert_eq!(folders[0].description, "精选");
    }

    #[test]
    fn test_parse_page_empty_hint_uses_visible_directory_message_only() {
        let empty = parse_page(
            r#"<script>var url='/filemoreajax.php?file=9';</script><div class="empty">暂无文件</div>"#,
            &test_page_url(),
        );
        assert!(empty.empty_hint);

        let script_only = parse_page(
            r#"<script>var url='/filemoreajax.php?file=9'; var old='暂无文件';</script><div>正常目录</div>"#,
            &test_page_url(),
        );
        assert!(!script_only.empty_hint);
    }

    #[test]
    fn test_file_description_modern_priority_entities_and_visible_anchor_targets() {
        let base = Url::parse("https://relay.example.net/redirected/deep/file").unwrap();
        let html = r#"<div class="file-des">次选描述</div>
        <div class="n_box_des">其他描述</div>
        <div class="appdes">文件简介：使用&amp;配置<br><a href="../docs/guide?x=1&amp;y=2">手册&#x6307;南</a><br><a href="https://www.example.com/download">https://www.example.com/download</a></div>
        <meta name="description" content="网页元数据">"#;
        assert_eq!(
            parse_file_description(html, &base),
            "使用&配置\n手册指南 https://relay.example.net/redirected/docs/guide?x=1&y=2\nhttps://www.example.com/download"
        );
        assert_eq!(
            parse_single_file_page(
                &format!(r#"<div id="filenajax">工具.apk</div>{html}"#),
                &base
            )
            .unwrap()
            .description,
            parse_file_description(html, &base)
        );
        assert_eq!(
            parse_file_description(
                r#"<div class="appdes"><a href="/docs"><b>官</b><br>方</a></div>"#,
                &base
            ),
            "官\n方 https://relay.example.net/docs"
        );
    }

    #[test]
    fn test_file_description_legacy_table_and_fallback_precedence() {
        let base = Url::parse("https://relay.example.net/shares/final").unwrap();
        let legacy = r#"<table><tr><td><span>文件描述：</span><br>第一行&#x4E2D;&#25991;<br/><a href="/readme?type=a&amp;lang=zh">查看文档</a></td></tr></table>"#;
        let html = format!(
            r#"{legacy}<div id="info">纯文本回退</div><meta name="description" content="网页元数据">"#
        );
        assert_eq!(
            parse_file_description(&html, &base),
            "第一行中文\n查看文档 https://relay.example.net/readme?type=a&lang=zh"
        );
        for class in ["file-des", "n_box_des", "n_file_info", "fileinfo"] {
            let html = format!(
                r#"<div class="{class}">容器介绍<br><a href="../help">帮助</a></div>{html}"#
            );
            assert_eq!(
                parse_file_description(&html, &base),
                "容器介绍\n帮助 https://relay.example.net/help",
                "class: {class}"
            );
        }
        assert_eq!(
            parse_file_description(
                r#"<div id="info">备用<a href="/should-not-leak">可见字</a></div><meta name="description" content="元数据">"#,
                &base
            ),
            "备用可见字"
        );
        assert_eq!(
            parse_file_description(
                r#"<meta property="og:description" content="网页&amp;说明">"#,
                &base
            ),
            "网页&说明"
        );
    }

    #[test]
    fn test_file_description_keeps_normal_prose_mentioning_size_and_upload_time() {
        let base = Url::parse("https://relay.example.net/s/tool").unwrap();
        let html = r#"<div class="appdes">说明中可查看文件大小和上传时间。</div>"#;
        assert_eq!(
            parse_file_description(html, &base),
            "说明中可查看文件大小和上传时间。"
        );
    }

    #[test]
    fn test_file_description_discards_size_only_metadata() {
        let base = Url::parse("https://www.example.com/s/file").unwrap();
        assert_eq!(
            parse_file_description(
                r#"<meta name="description" content="文件大小：1 M">"#,
                &base
            ),
            ""
        );
        assert_eq!(
            parse_file_description(
                r#"<div class="n_file_info">官网链接：https://example.com</div>"#,
                &base,
            ),
            "官网链接：https://example.com"
        );
    }

    #[test]
    fn test_page_template_detects_current_minimal_classic_and_unknown_layouts() {
        let minimal = r#"
            <link href="/assets/share/folder2.css">
            <link href="/assets/share/folder4.css">
            <div class="user-top"><div class="fileview"></div></div>
        "#;
        let classic = r#"
            <link href="/assets/img/t0.css">
            <link href="/assets/share/folder8.css">
            <div id='info'></div>
        "#;

        assert_eq!(page_template(minimal), PageTemplate::Minimal);
        assert_eq!(page_template(classic), PageTemplate::Classic);
        assert_eq!(
            page_template("<html>maintenance</html>"),
            PageTemplate::Unknown
        );
    }

    #[test]
    fn test_cancelled_share_is_terminal_only_for_unknown_non_directory_page() {
        assert!(is_cancelled_share(
            "<main> 文件 已取消分享，无法访问 </main>"
        ));
        assert!(is_cancelled_share("<p>文件不存在或已删除</p>"));
        assert!(is_cancelled_share("<p>来晚啦，该文件已经取消分享</p>"));
        assert!(!is_cancelled_share(
            "<script>url:'/filemoreajax.php?file=9'</script><p>旧提示：分享已取消</p>"
        ));
        assert!(!is_cancelled_share(
            r#"<link href="/assets/share/folder2.css"><link href="/assets/share/folder3.css"><div class="user-top fileview">分享已取消</div>"#
        ));
    }

    #[test]
    fn test_single_file_page_uses_content_markers_and_reads_real_metadata() {
        let html = r#"
            <title>旧标题.apk - 蓝奏云</title>
            <meta property="og:image" content="https://image.dmpdmp.com/image/ico/tool.png">
            <div class="appfile">
              <div id="filenajax">工具新版.apk</div>
              <span class="filesize">12.5 M</span>
              <div class="appdes">第一行<br>第二行</div>
              <a id="downurl" href="/tp/demo">下载</a>
            </div>
            <time>2026-07-15</time>
        "#;

        let base = Url::parse("https://www.example.com/s/tool").unwrap();
        let file =
            parse_single_file_page(html, &base).expect("current single-file page must parse");

        assert_eq!(file.title, "工具新版.apk");
        assert_eq!(file.icon_url, "https://image.dmpdmp.com/image/ico/tool.png");
        assert_eq!(file.size, "12.5 M");
        assert_eq!(file.time, "2026-07-15");
        assert_eq!(file.description, "第一行\n第二行");
    }

    #[test]
    fn test_single_file_detection_is_content_based_not_s_path_based() {
        let base = Url::parse("https://www.example.com/s/file").unwrap();
        assert!(parse_single_file_page(
            r#"<title>应用.apk - Lanzou</title><meta name="description" content="文件大小：8 M">"#,
            &base
        )
        .is_some());
        assert!(parse_single_file_page(
            r#"<iframe src="/fn?abc"></iframe><div class="appname">应用.apk</div>"#,
            &base
        )
        .is_some());
        assert!(parse_single_file_page(r#"<div id="filenajax">应用.apk</div>"#, &base).is_some());
        assert!(parse_single_file_page(
            r#"<title>目录 - 蓝奏云</title><script>url:'/filemoreajax.php?file=9'</script><a id="downurl" href="/tp/demo">下载</a>"#,
            &base
        )
        .is_none());
        assert!(parse_single_file_page("<html>普通页面</html>", &base).is_none());
    }

    #[test]
    fn test_verification_challenge_covers_waf_slider_and_real_share_pages() {
        for shell in [
            r#"<div id="aliyun_waf"><p>请完成以下操作，验证您是真人</p></div>"#,
            r#"<html><body class="nc_1_n1z">slider</body></html>"#,
            r#"<script>document.cookie='acw_sc__v2=1';</script>"#,
            r#"<div id="nocaptcha"></div>"#,
            r#"<p>Please verify that you are a real person to continue</p>"#,
            r#"<script>window._http_auto_ratelimit=1;</script>"#,
        ] {
            assert!(is_verification_challenge(shell), "missed: {shell}");
        }
        for share in [
            r#"<title>工具.apk - 蓝奏云</title><script>var ajaxdata='sig';</script>"#,
            r#"<script>url:'/filemoreajax.php?file=9';var slider='none';</script>"#,
        ] {
            assert!(!is_verification_challenge(share), "false positive: {share}");
        }
    }
}
