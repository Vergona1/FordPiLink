//! Expansion of shared short links (spec 09 section 9.4).
//!
//! Only https URLs on the configured hosts are fetched. Redirects are followed
//! by hand so every hop is checked against the allow-list and against private
//! address ranges. The body read is capped.

use std::net::IpAddr;
use std::time::Duration;

use carlink_core::ServiceError;
use carlink_core::ServiceResult;
use carlink_core::config::LinkExpansionConfig;
use url::Url;

use crate::uri::host_allowed;

/// `true` for addresses a share link may never point at (loopback, private,
/// link-local, shared CGNAT, documentation and unspecified ranges).
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                // Benchmarking, multicast and reserved ranges.
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                || o[0] >= 224
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || o[0] == 0)
        }
        IpAddr::V6(v6) => {
            // `::ffff:a.b.c.d` reaches the IPv4 host: judge it as IPv4.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            // NAT64 (`64:ff9b::/96`) and 6to4 (`2002::/16`) carry an IPv4
            // address that is what the connection ends up at.
            let embedded = match seg {
                [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] | [0x2002, hi, lo, ..] => Some((hi, lo)),
                _ => None,
            };
            if let Some((hi, lo)) = embedded {
                let [a, b] = hi.to_be_bytes();
                let [c, d] = lo.to_be_bytes();
                return is_public(IpAddr::from([a, b, c, d]));
            }
            !(v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unspecified()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// Follows short-link redirects and returns the final URL.
///
/// Returns the input unchanged when it does not redirect. Errors are
/// `Denied` for hosts off the list and `Timeout` for the total budget.
pub async fn expand(
    client: &reqwest::Client,
    cfg: &LinkExpansionConfig,
    start: &str,
) -> ServiceResult<String> {
    let budget = Duration::from_millis(cfg.timeout_ms);
    match tokio::time::timeout(budget, follow(client, cfg, start)).await {
        Ok(result) => result,
        Err(_) => Err(ServiceError::timeout("short link did not expand in time")),
    }
}

async fn follow(
    client: &reqwest::Client,
    cfg: &LinkExpansionConfig,
    start: &str,
) -> ServiceResult<String> {
    if !cfg.enabled {
        return Err(ServiceError::denied("short-link expansion is disabled"));
    }
    let mut current = Url::parse(start).map_err(|_| ServiceError::invalid("bad link"))?;
    for _ in 0..=cfg.max_hops {
        if !host_allowed(&current, &cfg.allowed_hosts) {
            return Err(ServiceError::denied(
                "link host is not on the expansion list",
            ));
        }
        check_resolves_public(&current).await?;
        let response =
            client.get(current.as_str()).send().await.map_err(|e| {
                ServiceError::Unavailable(format!("link fetch: {}", e.without_url()))
            })?;
        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Ok(current.to_string());
            };
            current = current
                .join(location)
                .map_err(|_| ServiceError::invalid("bad redirect target"))?;
            continue;
        }
        if !status.is_success() {
            return Err(ServiceError::backend(format!(
                "link answered {}",
                status.as_u16()
            )));
        }
        let body = read_capped(response, cfg.max_body_bytes).await?;
        match canonical_from_html(&body) {
            Some(next) if next != current.as_str() => {
                current =
                    Url::parse(&next).map_err(|_| ServiceError::invalid("bad canonical link"))?;
            }
            _ => return Ok(current.to_string()),
        }
    }
    Err(ServiceError::backend("too many redirects"))
}

async fn check_resolves_public(url: &Url) -> ServiceResult<()> {
    let host = url
        .host_str()
        .ok_or_else(|| ServiceError::invalid("link has no host"))?;
    let addrs = tokio::net::lookup_host((host, 443))
        .await
        .map_err(|_| ServiceError::Unavailable("link host did not resolve".into()))?;
    let mut any = false;
    for addr in addrs {
        any = true;
        if !is_public(addr.ip()) {
            return Err(ServiceError::denied("link resolves to a private address"));
        }
    }
    if any {
        Ok(())
    } else {
        Err(ServiceError::Unavailable(
            "link host did not resolve".into(),
        ))
    }
}

async fn read_capped(mut response: reqwest::Response, cap: usize) -> ServiceResult<String> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ServiceError::backend(format!("link body: {}", e.without_url())))?
    {
        let room = cap.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= cap {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Finds `og:url` or a meta refresh target in a small HTML page.
///
/// The whole enclosing tag is read, so `content` may come before or after
/// the `property` / `http-equiv` attribute. Only `https` targets are
/// returned; the caller still checks the host before following it.
pub fn canonical_from_html(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    for marker in [
        "property=\"og:url\"",
        "property='og:url'",
        "http-equiv=\"refresh\"",
    ] {
        let Some(at) = lower.find(marker) else {
            continue;
        };
        let (Some(start), Some(end)) = (lower[..at].rfind('<'), lower[at..].find('>')) else {
            continue;
        };
        let tag = &html[start..at + end + 1];
        let Some(content) = attribute_value(tag, "content") else {
            continue;
        };
        // A meta refresh is "5; url=https://..." (the key may be in any case).
        let content_lower = content.to_ascii_lowercase();
        let from = content_lower.find("url=").map(|i| i + 4).unwrap_or(0);
        let target = content[from..].trim_matches(['\'', '"', ' ']);
        if target.starts_with("https://") {
            return Some(target.to_string());
        }
    }
    None
}

/// The value of a whole attribute name in a tag (`data-content` does not match
/// `content`). Quoted values only.
fn attribute_value(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let key = format!("{name}=");
    let at = lower
        .match_indices(&key)
        .map(|(i, _)| i)
        .find(|&i| i > 0 && lower.as_bytes()[i - 1].is_ascii_whitespace())?
        + key.len();
    let rest = &tag[at..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let end = rest[1..].find(quote)?;
    Some(rest[1..1 + end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn og_url_is_found_whichever_attribute_comes_first() {
        let before = r#"<head><meta content="https://example.com/a" property="og:url"></head>"#;
        assert_eq!(
            canonical_from_html(before).as_deref(),
            Some("https://example.com/a")
        );
        let after = r#"<meta property='og:url' content='https://example.com/b'>"#;
        assert_eq!(
            canonical_from_html(after).as_deref(),
            Some("https://example.com/b")
        );
    }

    #[test]
    fn meta_refresh_target_is_read_in_any_case_and_only_over_https() {
        let upper = r#"<meta http-equiv="refresh" content="0; URL=https://maps.example/x">"#;
        assert_eq!(
            canonical_from_html(upper).as_deref(),
            Some("https://maps.example/x")
        );
        let plain = r#"<meta http-equiv="refresh" content="0; url=http://insecure.example/">"#;
        assert_eq!(canonical_from_html(plain), None);
    }

    #[test]
    fn data_content_does_not_match_content() {
        let html = r#"<meta data-content="https://wrong.example/" property="og:url">"#;
        assert_eq!(canonical_from_html(html), None);
    }

    #[test]
    fn private_and_special_addresses_are_refused() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.9",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "198.18.0.1",
            "224.0.0.251",
            "255.255.255.255",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} must be refused");
        }
        for ip in [
            "::1",
            "fd00::1",
            "fe80::1",
            "::",
            "::ffff:192.168.1.1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.5",
            "64:ff9b::c0a8:101",
            "2002:7f00:1::1",
            "ff02::fb",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} must be refused");
        }
        for ip in [
            "142.250.80.14",
            "8.8.8.8",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip} should be allowed");
        }
    }

    #[test]
    fn canonical_url_from_meta() {
        let html = r#"<html><head><meta property="og:url" content="https://www.google.com/maps/place/X/data=!3d1.5!4d2.5"></head></html>"#;
        assert_eq!(
            canonical_from_html(html).as_deref(),
            Some("https://www.google.com/maps/place/X/data=!3d1.5!4d2.5")
        );
        let refresh =
            r#"<meta http-equiv="refresh" content="0; url=https://waze.com/ul?ll=1.5%2C2.5">"#;
        assert_eq!(
            canonical_from_html(refresh).as_deref(),
            Some("https://waze.com/ul?ll=1.5%2C2.5")
        );
        assert!(canonical_from_html("<html>nothing</html>").is_none());
        // Only https targets are followed.
        let http = r#"<meta property="og:url" content="http://evil.example/">"#;
        assert!(canonical_from_html(http).is_none());
    }

    #[tokio::test]
    async fn off_list_hosts_are_denied_before_any_request() {
        crate::install_test_crypto();
        let cfg = LinkExpansionConfig::default();
        let client = crate::geocode::build_client(Duration::from_secs(1)).unwrap();
        let r = expand(&client, &cfg, "https://evil.example/x").await;
        assert!(matches!(r, Err(ServiceError::Denied(_))));
        let r = expand(&client, &cfg, "http://maps.app.goo.gl/x").await;
        assert!(matches!(r, Err(ServiceError::Denied(_))));
    }
}
