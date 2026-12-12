//! Shared network safety and bounded-read helpers for importers and plugins.
//!
//! Guards user-supplied URLs against SSRF (loopback, private RFC1918, link-local,
//! metadata endpoints, non-HTTP schemes, and unsafe redirects), enforces response
//! byte caps so remote endpoints cannot exhaust memory, and caps ZIP decompression.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::Url;

pub const MAX_WEB_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_BOOK_BYTES: usize = 80 * 1024 * 1024;
pub const MAX_ZIP_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_ZIP_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// True when `host` equals `domain` or is a subdomain of `domain` (case-insensitive).
/// Unlike `host.ends_with("x.com")`, this never matches `linux.com` or `evilwikipedia.org`.
pub fn is_host_or_sub(host: &str, domain: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    let d = domain.trim_start_matches('.').trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || d.is_empty() {
        return false;
    }
    h == d || (h.len() > d.len() && h.ends_with(&d) && h.as_bytes()[h.len() - d.len() - 1] == b'.')
}

/// True when `ip` is loopback, private, link-local, unspecified, multicast, CGNAT, or documentation.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 100.64.0.0/10 (CGNAT / Tailscale)
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // 0.0.0.0/8 ("this network")
        || o[0] == 0
        // 198.18.0.0/15 (benchmarking)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // 240.0.0.0/4 (reserved)
        || o[0] >= 240
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // fc00::/7 (unique local)
        || (segs[0] & 0xfe00) == 0xfc00
        // fe80::/10 (link-local)
        || (segs[0] & 0xffc0) == 0xfe80
        // fec0::/10 (deprecated site-local)
        || (segs[0] & 0xffc0) == 0xfec0
        // 2001:db8::/32 (documentation)
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
}

/// Validate a URL for safe outbound fetching (strict mode rejects loopback/private/local hosts).
pub fn check_url_strict(raw: &str, allow_loopback: bool) -> Result<Url, String> {
    let parsed = Url::parse(raw.trim()).map_err(|_| "That does not look like a valid link.".to_string())?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err("Only http and https links are supported.".to_string());
    }
    let Some(host) = parsed.host_str() else {
        return Err("That link has no host name.".to_string());
    };
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return Err("That link has no host name.".to_string());
    }
    if let Ok(ip) = lower.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if !(allow_loopback && ip.is_loopback()) && is_blocked_ip(ip) {
            return Err("Private or local network links are not allowed.".to_string());
        }
        return Ok(parsed);
    }
    if !allow_loopback
        && (lower == "localhost"
            || lower.ends_with(".localhost")
            || lower.ends_with(".local")
            || lower.ends_with(".internal")
            || lower == "metadata.google.internal")
    {
        return Err("Private or local network links are not allowed.".to_string());
    }
    Ok(parsed)
}

/// Validate a URL for outbound fetching. In unit tests (`cfg(test)`), loopback mock servers
/// are permitted so `wiremock` tests continue to work; production builds block loopback too.
pub fn check_url(raw: &str) -> Result<Url, String> {
    check_url_strict(raw, cfg!(test))
}

/// Resolve DNS for `url` and reject any private/loopback target IP (DNS rebinding guard).
pub async fn check_url_dns(url: &Url) -> Result<(), String> {
    let allow_loopback = cfg!(test);
    let Some(host) = url.host_str() else {
        return Err("That link has no host name.".to_string());
    };
    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if !(allow_loopback && ip.is_loopback()) && is_blocked_ip(ip) {
            return Err("Private or local network links are not allowed.".to_string());
        }
        return Ok(());
    }
    if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
        for addr in addrs {
            let ip = addr.ip();
            if !(allow_loopback && ip.is_loopback()) && is_blocked_ip(ip) {
                return Err("Private or local network links are not allowed.".to_string());
            }
        }
    }
    Ok(())
}

/// A `reqwest` redirect policy (max 10 hops) that validates every redirect target with [`check_url`].
pub fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("Too many redirects.");
        }
        if let Err(msg) = check_url(attempt.url().as_str()) {
            return attempt.error(msg);
        }
        attempt.follow()
    })
}

/// Read an HTTP response body up to `max` bytes, failing cleanly if the response exceeds `max`.
pub async fn read_bytes_limited(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > max as u64 {
            return Err(format!("That response is larger than {} MB.", max / (1024 * 1024)));
        }
    }
    let cap = resp.content_length().map(|l| (l as usize).min(max).min(1024 * 1024)).unwrap_or(0);
    let mut out = Vec::with_capacity(cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("Could not read that response ({}).", e.without_url()))? {
        if out.len().saturating_add(chunk.len()) > max {
            return Err(format!("That response is larger than {} MB.", max / (1024 * 1024)));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Read an HTTP response body as UTF-8 text (lossy on invalid bytes) up to `max` bytes.
pub async fn read_text_limited(resp: reqwest::Response, max: usize) -> Result<String, String> {
    let bytes = read_bytes_limited(resp, max).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read a ZIP entry with both a per-entry cap and a shared total uncompressed budget.
pub fn read_zip_limited<R: Read>(reader: R, max_entry: u64, budget: &mut u64) -> Result<Vec<u8>, String> {
    let cap = max_entry.min(*budget);
    let mut buf = Vec::new();
    let mut limited = reader.take(cap.saturating_add(1));
    limited.read_to_end(&mut buf).map_err(|e| format!("Could not read archive entry ({e})."))?;
    if buf.len() as u64 > cap {
        return Err("That archive is too large when unpacked.".to_string());
    }
    *budget = budget.saturating_sub(buf.len() as u64);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_matching_requires_exact_or_subdomain() {
        assert!(is_host_or_sub("x.com", "x.com"));
        assert!(is_host_or_sub("mobile.x.com", "x.com"));
        assert!(is_host_or_sub("EN.WIKIPEDIA.ORG.", "wikipedia.org"));
        assert!(!is_host_or_sub("linux.com", "x.com"));
        assert!(!is_host_or_sub("vox.com", "x.com"));
        assert!(!is_host_or_sub("netflix.com", "x.com"));
        assert!(!is_host_or_sub("evilwikipedia.org", "wikipedia.org"));
    }

    #[test]
    fn ssrf_guard_blocks_private_and_loopback_targets() {
        for bad in [
            "http://127.0.0.1/secret",
            "http://localhost:8080/api",
            "http://foo.localhost/x",
            "http://[::1]/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/",
            "http://172.16.0.5/",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "file:///etc/passwd",
            "ftp://example.com/a",
        ] {
            assert!(check_url_strict(bad, false).is_err(), "expected {bad} to be blocked");
        }
        assert!(check_url_strict("https://example.com/article", false).is_ok());
        assert!(check_url_strict("http://127.0.0.1:9999/test", true).is_ok());
    }

    #[test]
    fn zip_limit_stops_decompression_bombs() {
        let big = vec![b'a'; 100];
        let mut budget = 50;
        assert!(read_zip_limited(big.as_slice(), 100, &mut budget).is_err());
        let small = vec![b'a'; 20];
        let got = read_zip_limited(small.as_slice(), 100, &mut budget).unwrap();
        assert_eq!(got.len(), 20);
        assert_eq!(budget, 30);
    }
}
