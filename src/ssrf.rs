use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, ORIGIN, REFERER, USER_AGENT},
    Client, Method, Response, StatusCode,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    process::Stdio,
    time::Duration,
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
    // Deprecated IPv4-compatible ::0.0.0.0/96
    if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
        return true;
    }
    // 6to4 2002::/16 (embedded IPv4 in segments 1..=2)
    if seg[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            seg[1] as u8,
            (seg[2] >> 8) as u8,
            seg[2] as u8,
        );
        if is_blocked_v4(v4) {
            return true;
        }
    }
    // NAT64 well-known prefix 64:ff9b::/96 (embedded IPv4 in segments 6..=7)
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        let v4 = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        );
        if is_blocked_v4(v4) {
            return true;
        }
    }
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

pub async fn validate_and_resolve_public_url(raw: &str) -> Result<(Url, Vec<SocketAddr>), String> {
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
        return Ok((parsed, vec![SocketAddr::new(ip, port)]));
    }

    let addrs = lookup_host((host, port))
        .await
        .map_err(|e| format!("DNS resolution failed for {host}: {e}"))?;
    let mut resolved = Vec::new();
    for sock in addrs {
        if is_blocked_ip(sock.ip()) {
            return Err(format!(
                "Host {host} resolved to blocked internal IP {}",
                sock.ip()
            ));
        }
        resolved.push(sock);
    }
    if resolved.is_empty() {
        return Err(format!("Host {host} resolved to no addresses"));
    }
    Ok((parsed, resolved))
}

pub async fn validate_public_url(raw: &str) -> Result<Url, String> {
    validate_and_resolve_public_url(raw).await.map(|(u, _)| u)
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

        if is_redirect_status(status) {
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

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

pub async fn fetch_validated(
    client: &Client,
    method: Method,
    raw_url: &str,
    headers: &HeaderMap,
) -> Result<(Url, Response), String> {
    let (mut current, mut addrs) = validate_and_resolve_public_url(raw_url).await?;
    for _ in 0..=MAX_REDIRECTS {
        let pinned_client = if let Some(host) = current.host_str() {
            let bare = host.trim_matches(|c| c == '[' || c == ']');
            if bare.parse::<IpAddr>().is_err() && !addrs.is_empty() {
                Some(
                    Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .connect_timeout(Duration::from_secs(30))
                        .read_timeout(Duration::from_secs(120))
                        .resolve_to_addrs(host, &addrs)
                        .build()
                        .map_err(|e| format!("Build pinned HTTP client failed: {e}"))?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let req_client = pinned_client.as_ref().unwrap_or(client);
        let resp = req_client
            .request(method.clone(), current.clone())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if is_redirect_status(resp.status()) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Redirect without Location header".to_string())?;
            let next = current
                .join(loc)
                .map_err(|e| format!("Invalid redirect Location: {e}"))?;
            let (validated, next_addrs) = validate_and_resolve_public_url(next.as_str()).await?;
            current = validated;
            addrs = next_addrs;
            continue;
        }
        return Ok((current, resp));
    }
    Err("Too many redirects".to_string())
}

/// Perform a DNS-pinned, redirect-validated HEAD request through `Policy::none()`.
pub async fn head_validated(
    raw_url: &str,
    headers: &HeaderMap,
    timeout_secs: u64,
) -> Result<(Url, Response), String> {
    let (mut current, mut addrs) = validate_and_resolve_public_url(raw_url).await?;
    for _ in 0..=MAX_REDIRECTS {
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(timeout_secs.max(1)));
        if let Some(host) = current.host_str() {
            let bare = host.trim_matches(|c| c == '[' || c == ']');
            if bare.parse::<IpAddr>().is_err() && !addrs.is_empty() {
                builder = builder.resolve_to_addrs(host, &addrs);
            }
        }
        let client = builder
            .build()
            .map_err(|e| format!("Build pinned HTTP client failed: {e}"))?;
        let resp = client
            .request(Method::HEAD, current.clone())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if is_redirect_status(resp.status()) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Redirect without Location header".to_string())?;
            let next = current
                .join(loc)
                .map_err(|e| format!("Invalid redirect Location: {e}"))?;
            let (validated, next_addrs) = validate_and_resolve_public_url(next.as_str()).await?;
            current = validated;
            addrs = next_addrs;
            continue;
        }
        return Ok((current, resp));
    }
    Err("Too many redirects".to_string())
}

pub fn is_magnet_uri(raw: &str) -> bool {
    raw.trim().to_ascii_lowercase().starts_with("magnet:?")
}

pub fn is_torrent_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if is_magnet_uri(trimmed) {
        return true;
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        let path_lower = parsed.path().to_ascii_lowercase();
        if path_lower.ends_with(".torrent") {
            return true;
        }
    }
    let before_q = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    before_q.ends_with(".torrent")
}

pub fn is_metalink_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let path_lower = Url::parse(trimmed)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|_| {
            trimmed
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
        });
    path_lower.ends_with(".metalink") || path_lower.ends_with(".meta4")
}

pub fn is_http_or_magnet_url(raw: &str) -> bool {
    let t = raw.trim();
    if is_magnet_uri(t) {
        return true;
    }
    matches!(
        Url::parse(t).ok().map(|u| u.scheme().to_string()).as_deref(),
        Some("http" | "https")
    )
}

pub fn magnet_display_name(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !parsed.scheme().eq_ignore_ascii_case("magnet") {
        return None;
    }
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("dn") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn magnet_info_hash(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !parsed.scheme().eq_ignore_ascii_case("magnet") {
        return None;
    }
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("xt") {
            let low = v.to_ascii_lowercase();
            if let Some(h) = low.strip_prefix("urn:btih:") {
                let clean = h.trim();
                if !clean.is_empty() {
                    return Some(clean.to_string());
                }
            }
            if let Some(h) = low.strip_prefix("urn:btmh:1220") {
                let clean = h.trim();
                if !clean.is_empty() {
                    return Some(clean.to_string());
                }
            }
        }
    }
    None
}

pub fn extension_from_content_type(ct: &str) -> Option<&'static str> {
    let base = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match base.as_str() {
        "video/mp4" => Some(".mp4"),
        "video/x-m4v" => Some(".m4v"),
        "video/webm" => Some(".webm"),
        "video/x-matroska" => Some(".mkv"),
        "video/quicktime" => Some(".mov"),
        "video/x-msvideo" => Some(".avi"),
        "video/mp2t" => Some(".ts"),
        "audio/mpeg" => Some(".mp3"),
        "audio/mp4" | "audio/x-m4a" => Some(".m4a"),
        "audio/aac" => Some(".aac"),
        "audio/flac" => Some(".flac"),
        "audio/wav" | "audio/x-wav" => Some(".wav"),
        "audio/ogg" => Some(".ogg"),
        "image/jpeg" => Some(".jpg"),
        "image/png" => Some(".png"),
        "image/webp" => Some(".webp"),
        "image/gif" => Some(".gif"),
        "application/pdf" => Some(".pdf"),
        "application/zip" | "application/x-zip-compressed" => Some(".zip"),
        "application/x-rar-compressed" | "application/vnd.rar" => Some(".rar"),
        "application/x-7z-compressed" => Some(".7z"),
        "application/gzip" | "application/x-gzip" => Some(".gz"),
        "application/x-tar" => Some(".tar"),
        "application/x-bittorrent" => Some(".torrent"),
        "application/metalink4+xml" | "application/metalink+xml" => Some(".metalink"),
        _ => None,
    }
}

fn extract_extension_from_name(raw: &str) -> Option<String> {
    let leaf = raw.trim().rsplit(['/', '\\']).next().unwrap_or("").trim();
    let (_, ext) = leaf.rsplit_once('.')?;
    if ext.is_empty()
        || ext.len() > 8
        || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let lower = ext.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "php" | "asp" | "aspx" | "jsp" | "cgi" | "htm" | "html" | "do" | "action"
    ) {
        return None;
    }
    Some(format!(".{lower}"))
}

pub fn infer_filename_extension(
    url: &Url,
    content_disposition_raw_name: Option<&str>,
    content_type: Option<&str>,
) -> Option<String> {
    if let Some(cd_name) = content_disposition_raw_name {
        if let Some(ext) = extract_extension_from_name(cd_name) {
            return Some(ext);
        }
    }
    if let Some(seg) = url.path_segments().and_then(|mut s| s.next_back()) {
        let decoded = percent_decode_utf8(seg);
        if let Some(ext) = extract_extension_from_name(&decoded) {
            return Some(ext);
        }
    }
    if let Some(ct) = content_type {
        if let Some(ext) = extension_from_content_type(ct) {
            return Some(ext.to_string());
        }
    }
    None
}

pub fn ensure_filename_extension(name: &str, ext: &str) -> String {
    let trimmed = name.trim();
    let norm_ext = if ext.starts_with('.') {
        ext.to_ascii_lowercase()
    } else if !ext.is_empty() {
        format!(".{}", ext.to_ascii_lowercase())
    } else {
        return trimmed.to_string();
    };
    if norm_ext.len() <= 1 || norm_ext.len() > 10 {
        return trimmed.to_string();
    }
    if trimmed.to_ascii_lowercase().ends_with(&norm_ext) {
        return trimmed.to_string();
    }
    if let Some(existing) = extract_extension_from_name(trimmed) {
        // Keep an already-present recognized file extension (avoid `movie.mkv.mp4`).
        if matches!(
            existing.as_str(),
            ".mp4" | ".m4v" | ".mkv" | ".webm" | ".mov" | ".avi" | ".ts"
                | ".mp3" | ".m4a" | ".aac" | ".flac" | ".wav" | ".ogg"
                | ".zip" | ".tar" | ".gz" | ".7z" | ".rar" | ".iso"
                | ".pdf" | ".png" | ".jpg" | ".jpeg" | ".webp" | ".gif"
                | ".torrent" | ".metalink" | ".meta4" | ".bin" | ".exe" | ".apk" | ".dmg"
        ) {
            return trimmed.to_string();
        }
    }
    let max_stem = 120usize.saturating_sub(norm_ext.len());
    let mut stem = trimmed.to_string();
    if stem.len() > max_stem {
        stem.truncate(max_stem);
        while !stem.is_char_boundary(stem.len()) && !stem.is_empty() {
            stem.pop();
        }
        stem = stem.trim_end().to_string();
    }
    format!("{stem}{norm_ext}")
}

#[derive(Debug, Clone)]
pub struct ResolvedRedirect {
    pub final_url: Url,
    pub cd_filename: Option<String>,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    pub hops: usize,
}

fn parse_cd_raw_filename(raw: &str) -> Option<String> {
    for part in raw.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower
            .starts_with("filename*=")
            .then(|| &part["filename*=".len()..])
        {
            let val = rest.trim().trim_matches('"');
            let encoded = val.split_once("''").map(|(_, e)| e).unwrap_or(val);
            let decoded = percent_decode_utf8(encoded).trim().to_string();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in raw.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower
            .starts_with("filename=")
            .then(|| &part["filename=".len()..])
        {
            let decoded = percent_decode_utf8(rest.trim().trim_matches('"'))
                .trim()
                .to_string();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

/// Follows HTTP redirects (301/302/303/307/308) with SSRF validation and DNS pinning
/// at every hop, using a fresh TLS connection per hop so cross-subdomain CDNs (e.g.
/// Cloudflare SNI checks on `www.*` -> `videos.*`) never hit TLS socket reuse 403s.
/// Falls back from HEAD to `GET Range: bytes=0-0` if HEAD is rejected (403/405/501).
pub async fn resolve_redirect_url(
    raw_url: &str,
    headers: &HeaderMap,
    timeout_secs: u64,
) -> Result<ResolvedRedirect, String> {
    let (mut current, mut addrs) = validate_and_resolve_public_url(raw_url).await?;
    let mut hops = 0usize;
    let per_hop_timeout = Duration::from_secs(timeout_secs.clamp(3, 25));

    for _ in 0..=MAX_REDIRECTS {
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(per_hop_timeout);
        if let Some(host) = current.host_str() {
            let bare = host.trim_matches(|c| c == '[' || c == ']');
            if bare.parse::<IpAddr>().is_err() && !addrs.is_empty() {
                builder = builder.resolve_to_addrs(host, &addrs);
            }
        }
        let hop_client = builder
            .build()
            .map_err(|e| format!("Build pinned HTTP client failed: {e}"))?;

        let mut resp = hop_client
            .request(Method::HEAD, current.clone())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|e| format!("Redirect probe failed: {e}"))?;

        if matches!(
            resp.status(),
            StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ) {
            let mut get_hdrs = headers.clone();
            get_hdrs.insert(reqwest::header::RANGE, HeaderValue::from_static("bytes=0-0"));
            if let Ok(r2) = hop_client
                .request(Method::GET, current.clone())
                .headers(get_hdrs)
                .send()
                .await
            {
                resp = r2;
            }
        }

        if is_redirect_status(resp.status()) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Redirect without Location header".to_string())?;
            let next = current
                .join(loc)
                .map_err(|e| format!("Invalid redirect Location: {e}"))?;
            let (validated, next_addrs) = validate_and_resolve_public_url(next.as_str()).await?;
            current = validated;
            addrs = next_addrs;
            hops += 1;
            continue;
        }

        let cd_filename = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_cd_raw_filename);
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let content_length = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|cr| cr.rsplit('/').next())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .or_else(|| {
                resp.headers()
                    .get(reqwest::header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .filter(|&n| n > 0)
            });

        return Ok(ResolvedRedirect {
            final_url: current,
            cd_filename,
            content_type,
            content_length,
            hops,
        });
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

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h1), Some(h2)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h1 << 4) | h2) as u8);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn strip_known_media_ext(raw: &str) -> String {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    for ext in [
        ".m3u8", ".m3u", ".mp4", ".m4v", ".mkv", ".webm", ".mov", ".ts", ".mpd", ".woff2", ".png",
        ".txt",
    ] {
        if lower.ends_with(ext) && s.len() > ext.len() {
            return s[..s.len() - ext.len()].to_string();
        }
    }
    s.to_string()
}

pub fn is_generic_placeholder_name(raw: &str) -> bool {
    let norm = strip_known_media_ext(raw)
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '|' | '-' | '_' | '.' | ':'))
        .to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "" | "embed"
            | "player"
            | "video"
            | "stream"
            | "watch"
            | "iframe"
            | "frame"
            | "untitled"
            | "default"
            | "about:blank"
            | "loading"
            | "redirect"
    )
}

pub fn is_generic_stream_name(raw: &str) -> bool {
    let norm = strip_known_media_ext(raw)
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '|' | '-' | '_' | '.' | ':'))
        .to_ascii_lowercase();
    if norm.len() < 2 {
        return true;
    }
    if is_generic_placeholder_name(&norm)
        || matches!(
            norm.as_str(),
            "index"
                | "master"
                | "playlist"
                | "chunklist"
                | "media"
                | "clip"
                | "hls"
                | "hls2"
                | "hls3"
                | "v"
                | "e"
                | "home"
                | "main"
                | "error"
                | "403"
                | "404"
                | "index-v1-a1"
                | "index-v1"
                | "index-a1"
        )
    {
        return true;
    }
    if norm.starts_with("index-v")
        || norm.starts_with("chunklist")
        || norm.starts_with("seg_")
        || norm.starts_with("segment")
    {
        return true;
    }
    if norm.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'_') {
        return true;
    }
    let trimmed_suffix = norm
        .trim_end_matches("_n")
        .trim_end_matches("_h")
        .trim_end_matches("_l")
        .trim_end_matches("_x");
    if !trimmed_suffix.contains(' ')
        && !trimmed_suffix.contains('-')
        && !trimmed_suffix.contains('.')
        && trimmed_suffix.len() >= 9
        && trimmed_suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        let has_alpha = trimmed_suffix.bytes().any(|b| b.is_ascii_alphabetic());
        let has_digit = trimmed_suffix.bytes().any(|b| b.is_ascii_digit());
        let is_hex = trimmed_suffix.bytes().all(|b| b.is_ascii_hexdigit());
        if is_hex || (has_alpha && has_digit) {
            return true;
        }
    }
    false
}

pub fn parse_content_disposition_filename(raw: &str) -> Option<String> {
    for part in raw.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower
            .starts_with("filename*=")
            .then(|| &part["filename*=".len()..])
        {
            let val = rest.trim().trim_matches('"');
            let encoded = val.split_once("''").map(|(_, e)| e).unwrap_or(val);
            let decoded = percent_decode_utf8(encoded);
            let stem = strip_known_media_ext(&decoded).trim().to_string();
            if !is_generic_stream_name(&stem) {
                return Some(stem);
            }
        }
    }
    for part in raw.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower
            .starts_with("filename=")
            .then(|| &part["filename=".len()..])
        {
            let decoded = percent_decode_utf8(rest.trim().trim_matches('"'));
            let stem = strip_known_media_ext(&decoded).trim().to_string();
            if !is_generic_stream_name(&stem) {
                return Some(stem);
            }
        }
    }
    None
}

pub fn derive_name_from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    for (k, v) in parsed.query_pairs() {
        let kl = k.to_ascii_lowercase();
        if matches!(kl.as_str(), "filename" | "file" | "title" | "name" | "dn") {
            let raw_stem = strip_known_media_ext(&v);
            if !is_generic_stream_name(&raw_stem) {
                let candidate = raw_stem.replace('_', " ").trim().to_string();
                if !is_generic_stream_name(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    for seg in segs.into_iter().rev() {
        let decoded = percent_decode_utf8(seg);
        let raw_stem = strip_known_media_ext(&decoded);
        if is_generic_stream_name(&raw_stem) {
            continue;
        }
        let stem = raw_stem.replace('_', " ");
        let clean = stem.trim();
        if !is_generic_stream_name(clean) {
            return Some(clean.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_name_filtering_and_url_derivation() {
        assert!(is_generic_stream_name("Embed"));
        assert!(is_generic_stream_name("index-v1-a1.m3u8"));
        assert!(is_generic_stream_name("i3m1dlw0nt96_n"));
        assert!(!is_generic_stream_name("SPSG-06-SEXTB NET-12152026-SV1"));
        assert!(!is_generic_stream_name("GIGP-74 Galactic Investigator"));

        assert_eq!(
            derive_name_from_url("https://cdn.example.com/hls2/01/08876/i3m1dlw0nt96_n/index-v1-a1.m3u8?t=abc"),
            None
        );
        assert_eq!(
            derive_name_from_url("https://cdn.example.com/movies/Big_Buck_Bunny_1080p.mp4"),
            Some("Big Buck Bunny 1080p".to_string())
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=\"fallback.mp4\"; filename*=UTF-8''My%20Video%20HD.mp4"),
            Some("My Video HD".to_string())
        );
    }

    #[test]
    fn head_validated_blocks_private_and_loopback_ips() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let h = HeaderMap::new();
            for bad in [
                "http://127.0.0.1:8080/preview.mp4",
                "http://169.254.169.254/latest/meta-data/",
                "http://10.0.0.1/internal",
                "http://[::1]:8080/test",
                "http://[::127.0.0.1]:8080/test",
                "http://[2002:7f00:0001::]:8080/test",
                "http://[64:ff9b::127.0.0.1]:8080/test",
                "file:///etc/passwd",
                "https://user:pass@example.com/a",
            ] {
                assert!(
                    head_validated(bad, &h, 5).await.is_err(),
                    "must block {bad}"
                );
            }
            assert!(is_blocked_ip("::127.0.0.1".parse().unwrap()));
            assert!(is_blocked_ip("2002:7f00:0001::".parse().unwrap()));
            assert!(is_blocked_ip("64:ff9b::127.0.0.1".parse().unwrap()));
            assert!(!is_blocked_ip("2002:0808:0808::".parse().unwrap()));
            assert!(!is_blocked_ip("64:ff9b::8.8.8.8".parse().unwrap()));
        });
    }

    #[test]
    fn magnet_torrent_and_extension_helpers() {
        let mag = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu+24.04+Desktop";
        assert!(is_magnet_uri(mag));
        assert!(is_torrent_url(mag));
        assert!(is_http_or_magnet_url(mag));
        assert_eq!(magnet_display_name(mag), Some("Ubuntu 24.04 Desktop".to_string()));
        assert_eq!(
            magnet_info_hash(mag),
            Some("0123456789abcdef0123456789abcdef01234567".to_string())
        );

        assert!(is_torrent_url("https://example.com/files/linux.TORRENT?token=abc"));
        assert!(!is_torrent_url("https://example.com/video.mp4"));
        assert!(is_metalink_url("https://example.com/a.meta4?x=1"));
        assert!(is_metalink_url("https://example.com/a.metalink"));

        let pexels = Url::parse("https://videos.pexels.com/video-files/6567877/6567877-uhd_4096_2160_25fps.mp4").unwrap();
        assert_eq!(
            infer_filename_extension(&pexels, None, Some("video/mp4")),
            Some(".mp4".to_string())
        );
        assert_eq!(
            ensure_filename_extension("6567877-uhd 4096 2160 25fps", ".mp4"),
            "6567877-uhd 4096 2160 25fps.mp4"
        );
        assert_eq!(
            ensure_filename_extension("movie.mkv", ".mp4"),
            "movie.mkv"
        );
        let redir_no_ext = Url::parse("https://cdn.example.com/download?id=9").unwrap();
        assert_eq!(
            infer_filename_extension(&redir_no_ext, Some("clip.webm"), Some("application/octet-stream")),
            Some(".webm".to_string())
        );
        assert_eq!(
            infer_filename_extension(&redir_no_ext, None, Some("video/mp4; charset=binary")),
            Some(".mp4".to_string())
        );
    }
}
