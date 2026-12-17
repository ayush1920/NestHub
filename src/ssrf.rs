use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, ORIGIN, REFERER, USER_AGENT},
    Client, Method, Response, StatusCode,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    process::Stdio,
};
use tokio::{net::lookup_host, process::Command};
use url::Url;

const MAX_REDIRECTS: usize = 5;

pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 0.0.0.0/8 "this network"
        || o[0] == 0
        // 100.64.0.0/10 CGNAT
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // 198.18.0.0/15 benchmarking
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // 240.0.0.0/4 reserved
        || o[0] >= 240
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    let seg = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // ULA fc00::/7
        || (seg[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (seg[0] & 0xffc0) == 0xfe80
        // Documentation 2001:db8::/32
        || (seg[0] == 0x2001 && seg[1] == 0x0db8)
}

pub async fn validate_public_url(raw: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw.trim()).map_err(|e| format!("Invalid URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("Unsupported URL scheme '{other}'")),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Credentials inside URL are not allowed".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "URL missing valid port".to_string())?;

    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(format!("Access to private/internal IP {ip} is blocked"));
        }
        return Ok(parsed);
    }

    let addrs = lookup_host((host, port))
        .await
        .map_err(|e| format!("DNS resolution failed for {host}: {e}"))?;
    let mut resolved_any = false;
    for sock in addrs {
        resolved_any = true;
        if is_blocked_ip(sock.ip()) {
            return Err(format!(
                "Host {host} resolved to blocked internal IP {}",
                sock.ip()
            ));
        }
    }
    if !resolved_any {
        return Err(format!("Host {host} resolved to no addresses"));
    }
    Ok(parsed)
}

pub fn default_user_agent() -> HeaderValue {
    HeaderValue::from_static(
        "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
    )
}

pub fn origin_from_url(u: &Url) -> Option<String> {
    let host = u.host_str()?;
    Some(match u.port() {
        Some(p) => format!("{}://{}:{}", u.scheme(), host, p),
        None => format!("{}://{}", u.scheme(), host),
    })
}

pub fn sanitize_headers(raw: &Option<HashMap<String, String>>) -> HeaderMap {
    let mut map = HeaderMap::new();
    let allowed = ["referer", "origin", "user-agent", "accept", "accept-language"];
    if let Some(src) = raw {
        for (k, v) in src {
            let lower = k.trim().to_ascii_lowercase();
            if !allowed.contains(&lower.as_str()) {
                continue;
            }
            if v.contains('\r') || v.contains('\n') || v.contains('\0') {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(lower.as_bytes()),
                HeaderValue::from_str(v.trim()),
            ) {
                map.insert(hn, hv);
            }
        }
    }
    if !map.contains_key(USER_AGENT) {
        map.insert(USER_AGENT, default_user_agent());
    }
    if !map.contains_key(ACCEPT) {
        map.insert(ACCEPT, HeaderValue::from_static("*/*"));
    }
    if !map.contains_key(ACCEPT_LANGUAGE) {
        map.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
    }
    if !map.contains_key(ORIGIN) {
        if let Some(orig) = map
            .get(REFERER)
            .and_then(|v| v.to_str().ok())
            .and_then(|r| Url::parse(r).ok())
            .and_then(|u| origin_from_url(&u))
            .and_then(|s| HeaderValue::from_str(&s).ok())
        {
            map.insert(ORIGIN, orig);
        }
    }
    map
}

pub fn build_header_strategies(
    raw: &Option<HashMap<String, String>>,
    target: &Url,
) -> Vec<(&'static str, HeaderMap)> {
    let primary = sanitize_headers(raw);
    let mut out = vec![("primary", primary.clone())];

    // Variant 2: origin-root Referer ("https://host/") when full path/query triggers hotlink checks
    if let Some(ref_url) = primary
        .get(REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| Url::parse(r).ok())
    {
        if let Some(orig) = origin_from_url(&ref_url) {
            let root_ref = format!("{orig}/");
            if primary.get(REFERER).and_then(|v| v.to_str().ok()) != Some(root_ref.as_str()) {
                let mut h2 = primary.clone();
                if let Ok(hv) = HeaderValue::from_str(&root_ref) {
                    h2.insert(REFERER, hv);
                }
                if let Ok(ov) = HeaderValue::from_str(&orig) {
                    h2.insert(ORIGIN, ov);
                }
                out.push(("origin-root", h2));
            }
        }
    }

    // Variant 3: no Referer / no Origin (for CDNs rejecting third-party embed referrers)
    if primary.contains_key(REFERER) || primary.contains_key(ORIGIN) {
        let mut h3 = primary.clone();
        h3.remove(REFERER);
        h3.remove(ORIGIN);
        out.push(("no-referer", h3));
    }

    // Variant 4: target self-origin Referer + Origin
    if let Some(target_orig) = origin_from_url(target) {
        let target_root = format!("{target_orig}/");
        if primary.get(ORIGIN).and_then(|v| v.to_str().ok()) != Some(target_orig.as_str()) {
            let mut h4 = primary;
            if let Ok(hv) = HeaderValue::from_str(&target_root) {
                h4.insert(REFERER, hv);
            }
            if let Ok(ov) = HeaderValue::from_str(&target_orig) {
                h4.insert(ORIGIN, ov);
            }
            out.push(("self-origin", h4));
        }
    }

    out
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some((i, i + 4));
        }
        if buf[i..].starts_with(b"\n\n") {
            return Some((i, i + 2));
        }
    }
    None
}

fn parse_http_block(raw_head: &[u8]) -> Option<(StatusCode, String, Option<String>)> {
    let text = String::from_utf8_lossy(raw_head);
    let mut lines = text.lines();
    let status_line = lines.next()?;
    let code_u16 = status_line
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let status = StatusCode::from_u16(code_u16).ok()?;
    let mut content_type = String::new();
    let mut location = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if kl == "content-type" {
                content_type = val.to_ascii_lowercase();
            } else if kl == "location" {
                location = Some(val.to_string());
            }
        }
    }
    Some((status, content_type, location))
}

pub async fn fetch_curl_validated(
    raw_url: &str,
    headers: &HeaderMap,
    max_bytes: Option<u64>,
) -> Result<(Url, StatusCode, String, Vec<u8>), String> {
    let mut current = validate_public_url(raw_url).await?;
    for _ in 0..=MAX_REDIRECTS {
        let mut cmd = Command::new("curl");
        cmd.arg("-sS")
            .arg("-i")
            .arg("--compressed")
            .arg("--proto")
            .arg("=http,https")
            .arg("--max-redirs")
            .arg("0")
            .arg("--connect-timeout")
            .arg("15")
            .arg("--max-time")
            .arg("60");
        if let Some(limit) = max_bytes {
            cmd.arg("--max-filesize").arg(limit.to_string());
        }

        for (k, v) in headers.iter() {
            if let Ok(val) = v.to_str() {
                cmd.arg("-H").arg(format!("{}: {}", k.as_str(), val));
            }
        }
        cmd.arg(current.as_str())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let out = cmd
            .output()
            .await
            .map_err(|e| format!("curl exec failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("curl failed: {}", err.trim()));
        }

        let mut slice = out.stdout.as_slice();
        let (status, ct, loc, body) = loop {
            let (end_hdr, body_start) =
                find_header_end(slice).ok_or_else(|| "Malformed curl HTTP response".to_string())?;
            let (st, ct, loc) =
                parse_http_block(&slice[..end_hdr]).ok_or_else(|| "Unparseable curl status".to_string())?;
            slice = &slice[body_start..];
            if st.is_informational() {
                continue;
            }
            break (st, ct, loc, slice.to_vec());
        };

        if status.is_redirection() {
            let loc_str = loc.ok_or_else(|| "Redirect without Location header".to_string())?;
            let next = current
                .join(&loc_str)
                .map_err(|e| format!("Invalid redirect Location: {e}"))?;
            current = validate_public_url(next.as_str()).await?;
            continue;
        }
        return Ok((current, status, ct, body));
    }
    Err("Too many redirects".to_string())
}

pub async fn fetch_validated(
    client: &Client,
    method: Method,
    raw_url: &str,
    headers: &HeaderMap,
) -> Result<(Url, Response), String> {
    let mut current = validate_public_url(raw_url).await?;
    for _ in 0..=MAX_REDIRECTS {
        let resp = client
            .request(method.clone(), current.clone())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Redirect without Location header".to_string())?;
            let next = current
                .join(loc)
                .map_err(|e| format!("Invalid redirect Location: {e}"))?;
            current = validate_public_url(next.as_str()).await?;
            continue;
        }
        return Ok((current, resp));
    }
    Err("Too many redirects".to_string())
}

pub fn sanitize_filename(raw: &str, fallback_ext: &str) -> String {
    let base = raw
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("video");
    let mut cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        cleaned = "video".to_string();
    }
    if cleaned.len() > 120 {
        cleaned.truncate(120);
    }
    if !fallback_ext.is_empty() && !cleaned.to_ascii_lowercase().ends_with(fallback_ext) {
        if let Some(stem) = cleaned.strip_suffix(".m3u8").or_else(|| cleaned.strip_suffix(".m3u")) {
            cleaned = format!("{stem}{fallback_ext}");
        } else {
            cleaned = format!("{cleaned}{fallback_ext}");
        }
    }
    cleaned
}
