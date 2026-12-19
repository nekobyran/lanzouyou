use reqwest::Url;

use super::{
    model::LibrarySource,
    resolve::{self, DirectExchangeDelays},
    url::{is_lanzou_host, normalize_public_share_url, SecurityPolicy},
};
use crate::error::{CoreError, CoreResult};

pub(crate) fn source_for(value: &str) -> CoreResult<Option<LibrarySource>> {
    let parsed = Url::parse(value).map_err(|_| CoreError::invalid("云内容地址无效"))?;
    let host = parsed.host_str().unwrap_or_default();
    if !is_lanzou_host(host) {
        return Ok(None);
    }
    if matches!(host, "api.ilanzou.com" | "apis.ilanzou.com")
        || parsed
            .path()
            .split('/')
            .filter(|part| !part.is_empty())
            .count()
            > 2
    {
        return Ok(None);
    }
    if matches!(host, "ilanzou.com" | "www.ilanzou.com") && !parsed.path().starts_with("/s/") {
        return Ok(None);
    }
    let password = parsed
        .query_pairs()
        .find(|(key, _)| matches!(key.as_ref(), "pwd" | "password" | "code"))
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    let share_url = normalize_public_share_url(value, &SecurityPolicy::Production)?;
    Ok(Some(LibrarySource {
        source_id: "cloud-content".to_owned(),
        title: String::new(),
        share_url,
        password,
    }))
}

pub(crate) fn read_file(source: &LibrarySource, limit: usize) -> CoreResult<Vec<u8>> {
    let (transport, resolved, agent) = resolve::resolve_with_transport(
        &source.source_id,
        &source.share_url,
        &source.password,
        SecurityPolicy::Production,
        DirectExchangeDelays::production(),
        None,
    )?;
    transport.get_direct_bytes_limited(
        &resolved.url,
        &source.share_url,
        agent.user_agent(),
        limit,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_share_keeps_access_code_in_core_source() {
        let ordinary = source_for("https://www.lanzoux.com/iPublic?pwd=a1B2")
            .unwrap()
            .unwrap();
        assert_eq!(ordinary.share_url, "https://www.lanzoux.com/iPublic");
        assert_eq!(ordinary.password, "a1B2");
        let premium = source_for("https://www.ilanzou.com/s/publicSample?code=a1B2")
            .unwrap()
            .unwrap();
        assert_eq!(premium.password, "a1B2");
        assert!(
            source_for("https://raw.githubusercontent.com/owner/repo/main/icon.png")
                .unwrap()
                .is_none()
        );
        assert!(
            source_for("https://www.lanzoux.com/disk/2026/10/12/image.png")
                .unwrap()
                .is_none()
        );
    }
}
