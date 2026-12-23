use crate::aria2::unique_filename;
use crate::models::{DownloadJob, DownloadOutcome, InspectResponse, JobStatus, VariantInfo};
use crate::ssrf::{
    build_header_strategies, derive_name_from_url, fetch_curl_validated, fetch_validated,
    is_generic_stream_name, parse_content_disposition_filename, sanitize_filename,
    sanitize_headers, validate_public_url,
};
use chrono::Utc;
use reqwest::{
    header::{HeaderMap, HeaderValue, CONTENT_DISPOSITION, CONTENT_ENCODING, RANGE},
    Client, Method, StatusCode,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Notify,
    task::JoinSet,
};
use url::Url;

const PLAYBACK_LOOKAHEAD_SECS: f64 = 180.0;
const MAX_FATAL_RETRY_ROUNDS: u32 = 8;
const MAX_NOT_FOUND_RETRY_ROUNDS: u32 = 6;
const MAX_EMPTY_RETRY_ROUNDS_LARGE: u32 = 4;
const MAX_EMPTY_RETRY_ROUNDS_DECOY: u32 = 2;

fn segment_retry_delay_ms(round: u32) -> u64 {
    match round {
        0 => 1500,
        1 => 3000,
        2 => 6000,
        3 => 10000,
        4 => 15000,
        5 => 20000,
        6 => 25000,
        _ => 30000,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentFailKind {
    Fatal,
    NotFound,
    EmptyPlaceholder { raw_len: usize },
}

fn max_retry_rounds(kind: SegmentFailKind) -> u32 {
    match kind {
        SegmentFailKind::Fatal => MAX_FATAL_RETRY_ROUNDS,
        SegmentFailKind::NotFound => MAX_NOT_FOUND_RETRY_ROUNDS,
        SegmentFailKind::EmptyPlaceholder { raw_len } => {
            if raw_len <= 256 {
                MAX_EMPTY_RETRY_ROUNDS_DECOY
            } else {
                MAX_EMPTY_RETRY_ROUNDS_LARGE
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SegmentRecord {
    size: u64,
    crc32: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ResumeMeta {
    total_segs: usize,
    seg_ext: String,
    is_encrypted: bool,
    #[serde(default)]
    total_duration_ms: u64,
    #[serde(default)]
    segments: HashMap<String, SegmentRecord>,
}

#[derive(Debug, Clone)]
struct SegmentSpec {
    index: usize,
    url: String,
    local_name: String,
    byte_range: Option<(u64, u64)>,
    start_secs: f64,
}

fn crc32_tables() -> &'static [[u32; 256]; 8] {
    static TABLES: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for i in 0..256usize {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if (c & 1) != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            t[0][i] = c;
        }
        for i in 0..256usize {
            let mut c = t[0][i];
            for k in 1..8 {
                c = (c >> 8) ^ t[0][(c & 0xFF) as usize];
                t[k][i] = c;
            }
        }
        t
    })
}

/// Incremental IEEE 802.3 CRC32 using slicing-by-8 (zero extra dependencies).
pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    let t = crc32_tables();
    crc = !crc;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let d0 = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let d1 = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = t[7][(d0 & 0xFF) as usize]
            ^ t[6][((d0 >> 8) & 0xFF) as usize]
            ^ t[5][((d0 >> 16) & 0xFF) as usize]
            ^ t[4][((d0 >> 24) & 0xFF) as usize]
            ^ t[3][(d1 & 0xFF) as usize]
            ^ t[2][((d1 >> 8) & 0xFF) as usize]
            ^ t[1][((d1 >> 16) & 0xFF) as usize]
            ^ t[0][((d1 >> 24) & 0xFF) as usize];
    }
    for &b in chunks.remainder() {
        crc = (crc >> 8) ^ t[0][((crc ^ b as u32) & 0xFF) as usize];
    }
    !crc
}

pub fn crc32_bytes(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

pub async fn compute_file_hashes(path: &Path) -> Result<(u64, String, String), String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file =
            std::fs::File::open(&path).map_err(|e| format!("open for verification: {e}"))?;
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        let mut crc: u32 = 0;
        let mut sha = Sha256::new();
        let mut total: u64 = 0;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("read for verification: {e}"))?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            crc = crc32_update(crc, chunk);
            sha.update(chunk);
            total = total.saturating_add(n as u64);
        }
        Ok((total, format!("{crc:08x}"), hex::encode(sha.finalize())))
    })
    .await
    .map_err(|e| format!("hash task join error: {e}"))?
}

pub async fn probe_media_streams(path: &Path) -> Result<(String, Option<f64>), String> {
    let out = Command::new("ffprobe")
        .arg("-v")
        .arg("error")
        .arg("-show_entries")
        .arg("format=duration,size:stream=codec_type,codec_name,width,height")
        .arg("-of")
        .arg("json")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("ffprobe exec failed: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("ffprobe container check failed: {}", err.trim()));
    }

    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("ffprobe parse error: {e}"))?;
    let streams = val["streams"].as_array().cloned().unwrap_or_default();
    if streams.is_empty() {
        return Err("Merged file contains 0 valid media streams".to_string());
    }

    let mut parts = Vec::new();
    for s in &streams {
        let stype = s["codec_type"].as_str().unwrap_or("unknown");
        let codec = s["codec_name"].as_str().unwrap_or("?");
        if stype == "video" {
            let w = s["width"].as_u64().unwrap_or(0);
            let h = s["height"].as_u64().unwrap_or(0);
            if w > 0 && h > 0 {
                parts.push(format!("video:{codec} ({w}x{h})"));
            } else {
                parts.push(format!("video:{codec}"));
            }
        } else {
            parts.push(format!("{stype}:{codec}"));
        }
    }
    let duration = val["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| *d > 0.0);

    let summary = match duration {
        Some(d) => format!("{} · {:.1}s", parts.join(", "), d),
        None => parts.join(", "),
    };
    Ok((summary, duration))
}

pub fn looks_like_hls(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains(".m3u8") || lower.contains(".m3u")
}

fn header_content_length(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .or_else(|| resp.content_length().filter(|&n| n > 0))
}

fn is_retryable_auth_status(st: StatusCode) -> bool {
    matches!(
        st,
        StatusCode::FORBIDDEN
            | StatusCode::UNAUTHORIZED
            | StatusCode::NOT_ACCEPTABLE
            | StatusCode::TOO_MANY_REQUESTS
    )
}

pub fn detect_container_magic(bytes: &[u8]) -> Option<&'static str> {
    let trimmed = trim_ascii_start_bytes(bytes);
    if trimmed.starts_with(b"#EXTM3U") {
        return Some("hls");
    }
    let head_ascii: Vec<u8> = trimmed.iter().take(32).map(|b| b.to_ascii_lowercase()).collect();
    if head_ascii.starts_with(b"<mpd") || head_ascii.starts_with(b"<?xml") && bytes.windows(4).take(512).any(|w| w.eq_ignore_ascii_case(b"<mpd")) {
        return Some("dash");
    }
    if head_ascii.starts_with(b"<!doctype html") || head_ascii.starts_with(b"<html") || head_ascii.starts_with(b"<head") {
        return Some("html");
    }
    if (trimmed.starts_with(b"{") || trimmed.starts_with(b"[")) && trimmed.windows(7).take(256).any(|w| w == b"\"error\"" || w == b"\"code\":") {
        return Some("json");
    }

    let looks_image = bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"GIF8")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"BM")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"));
    if looks_image {
        if let Some(clean) = strip_disguised_image_wrapper(bytes) {
            if clean.len() < bytes.len() && clean.first() == Some(&0x47) {
                return Some("mpegts-in-image");
            }
        }
        return Some("image");
    }

    if bytes.get(4..8) == Some(b"ftyp") {
        return Some("mp4");
    }
    if bytes.get(4..8).is_some_and(|tag| matches!(tag, b"styp" | b"moof" | b"sidx" | b"mdat" | b"moov")) {
        return Some("fmp4");
    }
    if bytes.starts_with(b"\x1a\x45\xdf\xa3") {
        return Some("webm");
    }
    if bytes.starts_with(b"FLV\x01") {
        return Some("flv");
    }
    if bytes.first() == Some(&0x47)
        && ((bytes.len() >= 189 && bytes.get(188) == Some(&0x47)) || bytes.len() == 188)
    {
        return Some("mpegts");
    }
    None
}

fn trim_ascii_start_bytes(mut s: &[u8]) -> &[u8] {
    while let Some((&b, rest)) = s.split_first() {
        if b.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn parse_content_range_total(resp: &reqwest::Response) -> Option<u64> {
    let raw = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    let total_part = raw.rsplit('/').next()?.trim();
    total_part.parse::<u64>().ok().filter(|&n| n > 0)
}

fn extract_playlist_suggested_name(playlist: &str) -> Option<String> {
    for raw_line in playlist.lines() {
        let line = raw_line.trim();
        if line.starts_with("#EXT-X-SESSION-DATA:") {
            let attrs = &line["#EXT-X-SESSION-DATA:".len()..];
            let data_id = extract_attr(attrs, "DATA-ID")
                .unwrap_or_default()
                .to_ascii_lowercase();
            if data_id.contains("title") || data_id.contains("name") {
                if let Some(val) = extract_attr(attrs, "VALUE") {
                    let clean = val.trim();
                    if !is_generic_stream_name(clean) {
                        return Some(clean.to_string());
                    }
                }
            }
        }
    }
    None
}

enum FetchedManifest {
    Direct {
        final_url: Url,
        content_length: Option<u64>,
        content_type: Option<String>,
        detected_format: Option<&'static str>,
        header_name: Option<String>,
    },
    Playlist {
        final_url: Url,
        text: String,
        winning_headers: HeaderMap,
        used_curl: bool,
        header_name: Option<String>,
    },
}

async fn read_sniffed_response(
    mut resp: reqwest::Response,
    final_url: Url,
    winning_headers: HeaderMap,
    allow_direct_shortcut: bool,
) -> Result<FetchedManifest, String> {
    let cl_header = header_content_length(&resp);
    let header_name = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_disposition_filename);
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ct_clean = ct.split(';').next().unwrap_or("").trim().to_string();
    let is_hls_ct = ct.contains("mpegurl") || ct.contains("m3u");
    let obviously_large_binary = (ct_clean.starts_with("video/") || ct_clean.starts_with("audio/"))
        && cl_header.is_some_and(|n| n > 2_000_000);

    if allow_direct_shortcut && obviously_large_binary && !is_hls_ct && !looks_like_hls(final_url.as_str()) {
        let inferred = if ct_clean.contains("mp4") {
            Some("mp4")
        } else if ct_clean.contains("webm") {
            Some("webm")
        } else if ct_clean.contains("mp2t") {
            Some("mpegts")
        } else {
            None
        };
        return Ok(FetchedManifest::Direct {
            final_url,
            content_length: cl_header,
            content_type: (!ct_clean.is_empty()).then_some(ct_clean),
            detected_format: inferred,
            header_name,
        });
    }

    let mut buf = Vec::with_capacity(4096);
    while buf.len() < 4096 {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                buf.extend_from_slice(&chunk);
                if buf.len() > 16 * 1024 * 1024 {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                if buf.is_empty() {
                    return Err(format!("Failed reading stream response: {e}"));
                }
                break;
            }
        }
    }

    let sniffed = detect_container_magic(&buf);
    let is_extm3u = sniffed == Some("hls");
    if allow_direct_shortcut && !is_extm3u && !is_hls_ct && !looks_like_hls(final_url.as_str()) {
        return Ok(FetchedManifest::Direct {
            final_url,
            content_length: cl_header,
            content_type: (!ct_clean.is_empty()).then_some(ct_clean),
            detected_format: sniffed,
            header_name,
        });
    }

    while let Ok(Some(chunk)) = resp.chunk().await {
        buf.extend_from_slice(&chunk);
        if buf.len() >= 16 * 1024 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    Ok(FetchedManifest::Playlist {
        final_url,
        text,
        winning_headers,
        used_curl: false,
        header_name,
    })
}

async fn fetch_manifest_resilient(
    client: &Client,
    raw_url: &str,
    raw_headers: &Option<HashMap<String, String>>,
    allow_direct_shortcut: bool,
) -> Result<FetchedManifest, String> {
    let target = validate_public_url(raw_url).await?;
    let strategies = build_header_strategies(raw_headers, &target);
    let mut last_err = String::from("Origin request failed");
    let mut saw_auth_block = false;

    for (_name, hdrs) in &strategies {
        match fetch_validated(client, Method::GET, raw_url, hdrs).await {
            Ok((final_url, resp)) => {
                let st = resp.status();
                if st.is_success() {
                    return read_sniffed_response(
                        resp,
                        final_url,
                        hdrs.clone(),
                        allow_direct_shortcut,
                    )
                    .await;
                }
                last_err = format!("Origin returned HTTP {st}");
                if !is_retryable_auth_status(st) {
                    return Err(last_err);
                }
                saw_auth_block = true;
            }
            Err(e) => {
                last_err = e;
            }
        }
    }

    // Fallback via OpenSSL curl when reqwest/rustls hits 401/403 (e.g. TLS JA3/WAF gate)
    if saw_auth_block {
        for (_name, hdrs) in &strategies {
            if let Ok((final_url, st, ct, body)) =
                fetch_curl_validated(raw_url, hdrs, Some(16 * 1024 * 1024)).await
            {
                if st.is_success() {
                    let ct_clean = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                    let is_hls_ct = ct.contains("mpegurl") || ct.contains("m3u");
                    let sniffed = detect_container_magic(&body);
                    if allow_direct_shortcut
                        && sniffed != Some("hls")
                        && !is_hls_ct
                        && !looks_like_hls(final_url.as_str())
                    {
                        let cl = if !body.is_empty() && st != StatusCode::PARTIAL_CONTENT {
                            Some(body.len() as u64)
                        } else {
                            None
                        };
                        return Ok(FetchedManifest::Direct {
                            final_url,
                            content_length: cl,
                            content_type: (!ct_clean.is_empty()).then_some(ct_clean),
                            detected_format: sniffed,
                            header_name: None,
                        });
                    }
                    let text = String::from_utf8_lossy(&body).into_owned();
                    return Ok(FetchedManifest::Playlist {
                        final_url,
                        text,
                        winning_headers: hdrs.clone(),
                        used_curl: true,
                        header_name: None,
                    });
                }
                last_err = format!("Origin returned HTTP {st}");
            }
        }
    }

    Err(last_err)
}

#[derive(Debug)]
enum FetchBytesError {
    NotFound(String),
    Gone(String),
    Fatal(String),
}

impl FetchBytesError {
    fn into_string(self) -> String {
        match self {
            FetchBytesError::NotFound(s)
            | FetchBytesError::Gone(s)
            | FetchBytesError::Fatal(s) => s,
        }
    }
}

fn classify_http_failure(st: StatusCode) -> FetchBytesError {
    match st {
        StatusCode::GONE => FetchBytesError::Gone(format!("HTTP {st}")),
        StatusCode::NOT_FOUND => FetchBytesError::NotFound(format!("HTTP {st}")),
        _ => FetchBytesError::Fatal(format!("HTTP {st}")),
    }
}

async fn wait_while_paused(pause_flag: &AtomicBool, cancel_flag: &AtomicBool) -> bool {
    while pause_flag.load(Ordering::Relaxed) {
        if cancel_flag.load(Ordering::Relaxed) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    !cancel_flag.load(Ordering::Relaxed)
}

#[derive(Clone, Copy)]
enum SkipOutcome {
    EmptyPlaceholder { raw_len: usize },
    NotFound,
}

enum SegmentTaskOutcome {
    Saved {
        index: usize,
        local_name: String,
        size: u64,
        crc32: u32,
    },
    SoftFail {
        index: usize,
        local_name: String,
        outcome: SkipOutcome,
        err: String,
    },
    RetryableFatal {
        index: usize,
        err: String,
    },
    Gone {
        index: usize,
        err: String,
    },
}

fn validate_and_slice_range(
    st: StatusCode,
    bytes: Vec<u8>,
    byte_range: Option<(u64, u64)>,
    expected_cl: Option<u64>,
) -> Result<Vec<u8>, FetchBytesError> {
    if let Some((start, end)) = byte_range {
        if end < start {
            return Err(FetchBytesError::Fatal("Invalid byte range".to_string()));
        }
        let exp_len = (end - start + 1) as usize;
        if st == StatusCode::PARTIAL_CONTENT {
            if bytes.len() != exp_len {
                return Err(FetchBytesError::Fatal(format!(
                    "Partial range mismatch: got {} of {exp_len} bytes",
                    bytes.len()
                )));
            }
            return Ok(bytes);
        }
        // Server ignored Range and returned 200 OK full resource: extract exact byte slice only
        let s = usize::try_from(start)
            .map_err(|_| FetchBytesError::Fatal("Byte range start overflow".to_string()))?;
        let e = s
            .checked_add(exp_len)
            .ok_or_else(|| FetchBytesError::Fatal("Byte range end overflow".to_string()))?;
        if bytes.len() < e {
            return Err(FetchBytesError::Fatal(format!(
                "HTTP 200 response ({}) shorter than requested byte range ..={end}",
                bytes.len()
            )));
        }
        return Ok(bytes[s..e].to_vec());
    }

    if let Some(exp) = expected_cl {
        if bytes.len() as u64 != exp {
            return Err(FetchBytesError::Fatal(format!(
                "truncated transfer: got {} of {exp} bytes",
                bytes.len()
            )));
        }
    }
    Ok(bytes)
}

async fn write_atomic_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let part = path.with_file_name(format!("{file_name}.part"));
    tokio::fs::write(&part, data)
        .await
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    if let Err(e) = tokio::fs::rename(&part, path).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(format!("commit {}: {e}", path.display()));
    }
    Ok(())
}

async fn fetch_bytes_resilient(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    prefer_curl: bool,
    try_curl_fallback: bool,
    byte_range: Option<(u64, u64)>,
) -> Result<Vec<u8>, FetchBytesError> {
    let mut effective_headers = headers.clone();
    if let Some((start, end)) = byte_range {
        if let Ok(hv) = HeaderValue::from_str(&format!("bytes={start}-{end}")) {
            effective_headers.insert(RANGE, hv);
        }
    }

    if prefer_curl {
        let (_, st, _, body) = fetch_curl_validated(url, &effective_headers, None)
            .await
            .map_err(FetchBytesError::Fatal)?;
        if st.is_success() {
            return validate_and_slice_range(st, body, byte_range, None);
        }
        return Err(classify_http_failure(st));
    }

    match fetch_validated(client, Method::GET, url, &effective_headers).await {
        Ok((_, resp)) if resp.status().is_success() => {
            let st = resp.status();
            let expected_len = if resp.headers().get(CONTENT_ENCODING).is_none() {
                header_content_length(&resp)
            } else {
                None
            };
            match resp.bytes().await {
                Ok(b) => validate_and_slice_range(st, b.to_vec(), byte_range, expected_len),
                Err(e) => {
                    if try_curl_fallback {
                        if let Ok((_, st2, _, body)) =
                            fetch_curl_validated(url, &effective_headers, None).await
                        {
                            if st2.is_success() {
                                return validate_and_slice_range(st2, body, byte_range, None);
                            }
                            return Err(classify_http_failure(st2));
                        }
                    }
                    Err(FetchBytesError::Fatal(format!("read error: {e}")))
                }
            }
        }
        Ok((_, resp)) if try_curl_fallback || is_retryable_auth_status(resp.status()) => {
            let st = resp.status();
            if let Ok((_, st2, _, body)) =
                fetch_curl_validated(url, &effective_headers, None).await
            {
                if st2.is_success() {
                    return validate_and_slice_range(st2, body, byte_range, None);
                }
                return Err(classify_http_failure(st2));
            }
            Err(classify_http_failure(st))
        }
        Ok((_, resp)) => Err(classify_http_failure(resp.status())),
        Err(e) => {
            if try_curl_fallback {
                if let Ok((_, st2, _, body)) =
                    fetch_curl_validated(url, &effective_headers, None).await
                {
                    if st2.is_success() {
                        return validate_and_slice_range(st2, body, byte_range, None);
                    }
                    return Err(classify_http_failure(st2));
                }
            }
            Err(FetchBytesError::Fatal(e))
        }
    }
}

/// Strips fake image headers (e.g. ByteDance/ImageX 70-byte PNG wrappers) prepended
/// to raw MPEG-TS chunks, and drops empty image-only placeholder segments.
fn strip_disguised_image_wrapper(bytes: &[u8]) -> Option<&[u8]> {
    let looks_image = bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"GIF8")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"BM")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"));
    if !looks_image {
        return Some(bytes);
    }

    let limit3 = bytes.len().saturating_sub(377).min(4096);
    for off in 0..limit3 {
        if bytes[off] == 0x47
            && bytes.get(off + 188) == Some(&0x47)
            && bytes.get(off + 376) == Some(&0x47)
        {
            return Some(&bytes[off..]);
        }
    }

    let limit2 = bytes.len().saturating_sub(189).min(4096);
    for off in 0..limit2 {
        if bytes[off] == 0x47 && bytes.get(off + 188) == Some(&0x47) {
            return Some(&bytes[off..]);
        }
    }

    if bytes.len() < 4096 {
        None
    } else {
        Some(bytes)
    }
}

fn rewrite_playlist_without_skipped(
    local_lines: &[String],
    skipped_files: &std::collections::HashSet<String>,
) -> String {
    let mut cleaned: Vec<String> = Vec::with_capacity(local_lines.len());
    let mut pending_meta: Vec<String> = Vec::new();
    let mut need_discontinuity = false;
    let mut emitted_any = false;

    for line in local_lines {
        if line.starts_with("#EXTINF:") || line.starts_with("#EXT-X-BYTERANGE:") {
            pending_meta.push(line.clone());
            continue;
        }
        if line.starts_with('#') {
            cleaned.extend(pending_meta.drain(..));
            cleaned.push(line.clone());
            continue;
        }
        if skipped_files.contains(line) {
            pending_meta.clear();
            if emitted_any {
                need_discontinuity = true;
            }
            continue;
        }
        if need_discontinuity && emitted_any {
            if cleaned.last().map(String::as_str) != Some("#EXT-X-DISCONTINUITY") {
                cleaned.push("#EXT-X-DISCONTINUITY".to_string());
            }
            need_discontinuity = false;
        }
        cleaned.extend(pending_meta.drain(..));
        cleaned.push(line.clone());
        emitted_any = true;
    }
    cleaned.join("\n") + "\n"
}

struct SegmentProbeSummary {
    estimated_bytes: Option<u64>,
    content_format: Option<String>,
    health_status: Option<String>,
    health_note: Option<String>,
    segments_probed: usize,
    segments_healthy: usize,
    segments_broken: usize,
}

enum SampleProbeResult {
    Healthy { size: Option<u64>, fmt: &'static str },
    Broken { reason: &'static str },
}

fn classify_segment_sample_bytes(
    status: StatusCode,
    sample: &[u8],
    reported_size: Option<u64>,
    is_encrypted: bool,
) -> SampleProbeResult {
    if !status.is_success() {
        return SampleProbeResult::Broken {
            reason: match status.as_u16() {
                410 => "expired 410",
                404 => "HTTP 404",
                403 | 401 => "HTTP 403/401",
                _ => "HTTP error",
            },
        };
    }

    let size_opt = reported_size.or_else(|| (!sample.is_empty()).then_some(sample.len() as u64));
    let magic = detect_container_magic(sample);
    if is_encrypted {
        if matches!(magic, Some("html" | "json" | "image")) || size_opt.is_some_and(|n| n <= 256) {
            return SampleProbeResult::Broken {
                reason: "invalid encrypted chunk",
            };
        }
        return SampleProbeResult::Healthy {
            size: size_opt,
            fmt: "hls-aes128",
        };
    }

    match magic {
        Some("image") => SampleProbeResult::Broken {
            reason: "empty image decoy",
        },
        Some("html") | Some("json") => SampleProbeResult::Broken {
            reason: "error payload",
        },
        Some("mpegts-in-image") => SampleProbeResult::Healthy {
            size: size_opt,
            fmt: "hls-mpegts (image wrapper)",
        },
        Some("mpegts") => SampleProbeResult::Healthy {
            size: size_opt,
            fmt: "hls-mpegts",
        },
        Some("fmp4") | Some("mp4") => SampleProbeResult::Healthy {
            size: size_opt,
            fmt: "hls-fmp4",
        },
        Some(_) | None => {
            if sample.len() <= 256 || size_opt.is_some_and(|n| n <= 256) {
                SampleProbeResult::Broken {
                    reason: "tiny/empty chunk",
                }
            } else {
                SampleProbeResult::Healthy {
                    size: size_opt,
                    fmt: "hls-media",
                }
            }
        }
    }
}

async fn probe_media_playlist_health_and_bytes(
    client: &Client,
    base_url: &Url,
    playlist: &str,
    headers: &HeaderMap,
    is_encrypted: bool,
) -> SegmentProbeSummary {
    let mut seg_urls: Vec<(String, Option<(u64, u64)>)> = Vec::new();
    let mut byterange_total = 0u64;
    let mut has_byteranges = false;
    let mut next_range: Option<(u64, u64)> = None;
    let mut running_offset = 0u64;
    let mut is_gap = false;

    for raw in playlist.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line == "#EXT-X-GAP" {
            is_gap = true;
            continue;
        }
        if let Some(spec) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            if let Some((start, end)) = parse_byterange_spec(spec, running_offset) {
                running_offset = end.saturating_add(1);
                next_range = Some((start, end));
                byterange_total = byterange_total.saturating_add(end - start + 1);
                has_byteranges = true;
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if is_gap {
            is_gap = false;
            next_range = None;
            continue;
        }
        if let Ok(resolved) = base_url.join(line) {
            seg_urls.push((resolved.to_string(), next_range.take()));
        } else {
            next_range = None;
        }
    }

    let br_est = (has_byteranges && byterange_total > 0).then_some(byterange_total);
    if seg_urls.is_empty() {
        return SegmentProbeSummary {
            estimated_bytes: br_est,
            content_format: None,
            health_status: None,
            health_note: None,
            segments_probed: 0,
            segments_healthy: 0,
            segments_broken: 0,
        };
    }

    let n = seg_urls.len();
    let mut sample_indices = Vec::new();
    for candidate in [0usize, 1, 2, n / 4, n / 2] {
        if candidate < n && !sample_indices.contains(&candidate) {
            sample_indices.push(candidate);
        }
    }

    let mut join_set = JoinSet::new();
    for idx in sample_indices {
        let c = client.clone();
        let (u, byte_range) = seg_urls[idx].clone();
        let h = headers.clone();
        join_set.spawn(async move {
            let mut req_headers = h;
            let (probe_start, probe_end) = match byte_range {
                Some((s, e)) => (s, e.min(s.saturating_add(4095))),
                None => (0, 4095),
            };
            if let Ok(hv) = HeaderValue::from_str(&format!("bytes={probe_start}-{probe_end}")) {
                req_headers.insert(RANGE, hv);
            }
            let Ok((_, mut resp)) = fetch_validated(&c, Method::GET, &u, &req_headers).await else {
                return Some(SampleProbeResult::Broken {
                    reason: "network error",
                });
            };
            let st = resp.status();
            if !st.is_success() {
                return Some(classify_segment_sample_bytes(st, &[], None, is_encrypted));
            }
            let reported_size = match byte_range {
                Some((s, e)) => Some(e - s + 1),
                None => parse_content_range_total(&resp).or_else(|| {
                    if st == StatusCode::OK {
                        header_content_length(&resp)
                    } else {
                        None
                    }
                }),
            };
            let mut sample = Vec::with_capacity(4096);
            while sample.len() < 4096 {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        let need = 4096 - sample.len();
                        sample.extend_from_slice(&chunk[..chunk.len().min(need)]);
                    }
                    _ => break,
                }
            }
            Some(classify_segment_sample_bytes(
                st,
                &sample,
                reported_size,
                is_encrypted,
            ))
        });
    }

    let fut = async {
        let mut sizes = Vec::new();
        let mut probed = 0usize;
        let mut healthy = 0usize;
        let mut broken = 0usize;
        let mut fmt_counts: HashMap<&'static str, usize> = HashMap::new();
        let mut broken_reasons: HashMap<&'static str, usize> = HashMap::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(Some(sample_res)) = res {
                probed += 1;
                match sample_res {
                    SampleProbeResult::Healthy { size, fmt } => {
                        healthy += 1;
                        *fmt_counts.entry(fmt).or_insert(0) += 1;
                        if let Some(len) = size.filter(|&l| l > 256) {
                            sizes.push(len);
                        }
                    }
                    SampleProbeResult::Broken { reason } => {
                        broken += 1;
                        *broken_reasons.entry(reason).or_insert(0) += 1;
                    }
                }
            }
        }
        let est_bytes = br_est.or_else(|| {
            (!sizes.is_empty()).then(|| {
                let avg = (sizes.iter().sum::<u64>() as f64) / (sizes.len() as f64);
                (avg * (n as f64)).round() as u64
            })
        });
        let top_fmt = fmt_counts
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(f, _)| f.to_string());
        let (health_status, health_note) = if probed == 0 {
            (None, None)
        } else if broken == 0 {
            let fmt_txt = top_fmt.as_deref().unwrap_or("valid chunks");
            (
                Some("healthy".to_string()),
                Some(format!("{healthy}/{probed} segments verified ({fmt_txt})")),
            )
        } else if healthy == 0 || broken * 3 >= probed {
            let mut reasons: Vec<String> = broken_reasons
                .into_iter()
                .map(|(r, c)| format!("{c} {r}"))
                .collect();
            reasons.sort();
            (
                Some("broken".to_string()),
                Some(format!("{broken}/{probed} segments broken ({})", reasons.join(", "))),
            )
        } else {
            let mut reasons: Vec<String> = broken_reasons
                .into_iter()
                .map(|(r, c)| format!("{c} {r}"))
                .collect();
            reasons.sort();
            (
                Some("degraded".to_string()),
                Some(format!("{healthy}/{probed} healthy · {}", reasons.join(", "))),
            )
        };
        SegmentProbeSummary {
            estimated_bytes: est_bytes,
            content_format: top_fmt,
            health_status,
            health_note,
            segments_probed: probed,
            segments_healthy: healthy,
            segments_broken: broken,
        }
    };
    tokio::time::timeout(Duration::from_secs(6), fut)
        .await
        .unwrap_or(SegmentProbeSummary {
            estimated_bytes: br_est,
            content_format: None,
            health_status: None,
            health_note: None,
            segments_probed: 0,
            segments_healthy: 0,
            segments_broken: 0,
        })
}

pub async fn inspect_media_url(
    client: &Client,
    raw_url: &str,
    raw_headers: &Option<HashMap<String, String>>,
) -> Result<InspectResponse, String> {
    let (final_url, text, winning_headers, _used_curl, header_name) =
        match fetch_manifest_resilient(client, raw_url, raw_headers, true).await? {
            FetchedManifest::Direct {
                final_url,
                content_length,
                content_type,
                detected_format,
                mut header_name,
            } => {
                let resolved_len = if content_length.is_some() {
                    content_length
                } else {
                    let target = validate_public_url(raw_url).await.ok();
                    if let Some(u) = target {
                        let strategies = build_header_strategies(raw_headers, &u);
                        let mut found = None;
                        for (_n, hdrs) in &strategies {
                            if let Ok((_, resp)) = fetch_validated(client, Method::HEAD, raw_url, hdrs).await {
                                if resp.status().is_success() {
                                    if header_name.is_none() {
                                        header_name = resp
                                            .headers()
                                            .get(CONTENT_DISPOSITION)
                                            .and_then(|v| v.to_str().ok())
                                            .and_then(parse_content_disposition_filename);
                                    }
                                    if let Some(len) = header_content_length(&resp) {
                                        found = Some(len);
                                        break;
                                    }
                                }
                            }
                        }
                        found
                    } else {
                        None
                    }
                };
                let (h_status, h_note) = match detected_format {
                    Some("html" | "json" | "image") => (
                        Some("broken".to_string()),
                        Some(format!("Returned {} content instead of media", detected_format.unwrap_or("non-media"))),
                    ),
                    Some(fmt) => (
                        Some("healthy".to_string()),
                        Some(format!("Verified {} container header", fmt.to_uppercase())),
                    ),
                    None => (None, content_type.clone()),
                };
                let suggested_name = header_name
                    .or_else(|| derive_name_from_url(final_url.as_str()))
                    .or_else(|| derive_name_from_url(raw_url));
                return Ok(InspectResponse {
                    kind: "direct".to_string(),
                    variants: Vec::new(),
                    segment_count: None,
                    duration_secs: None,
                    estimated_bytes: resolved_len,
                    encrypted: false,
                    is_live: false,
                    content_format: detected_format.map(str::to_string).or(content_type),
                    health_status: h_status,
                    health_note: h_note,
                    segments_probed: None,
                    segments_healthy: None,
                    segments_broken: None,
                    suggested_name,
                });
            }
            FetchedManifest::Playlist {
                final_url,
                text,
                winning_headers,
                used_curl,
                header_name,
            } => (final_url, text, winning_headers, used_curl, header_name),
        };

    let suggested_name = header_name
        .or_else(|| extract_playlist_suggested_name(&text))
        .or_else(|| derive_name_from_url(final_url.as_str()))
        .or_else(|| derive_name_from_url(raw_url));

    if !text.trim_start().starts_with("#EXTM3U") {
        return Ok(InspectResponse {
            kind: "direct".to_string(),
            variants: Vec::new(),
            segment_count: None,
            duration_secs: None,
            estimated_bytes: None,
            encrypted: false,
            is_live: false,
            content_format: detect_container_magic(text.as_bytes()).map(str::to_string),
            health_status: None,
            health_note: None,
            segments_probed: None,
            segments_healthy: None,
            segments_broken: None,
            suggested_name,
        });
    }

    if text.contains("#EXT-X-STREAM-INF") {
        let mut variants = parse_master_variants(&final_url, &text);
        variants.sort_by(|a, b| b.bandwidth.cmp(&a.bandwidth));

        let mut seg_count: Option<usize> = None;
        let mut dur_secs: Option<f64> = None;
        let mut encrypted = false;
        let mut is_live = false;
        let mut probe = SegmentProbeSummary {
            estimated_bytes: None,
            content_format: None,
            health_status: None,
            health_note: None,
            segments_probed: 0,
            segments_healthy: 0,
            segments_broken: 0,
        };

        if let Some(first_var) = variants.first() {
            if let Ok(FetchedManifest::Playlist {
                final_url: var_final_url,
                text: sub_text,
                winning_headers: var_headers,
                ..
            }) = tokio::time::timeout(
                Duration::from_secs(5),
                fetch_manifest_resilient(client, &first_var.url, raw_headers, false),
            )
            .await
            .unwrap_or_else(|_| Err("variant timeout".to_string()))
            {
                if sub_text.trim_start().starts_with("#EXTM3U") {
                    let sub_stats = inspect_media_playlist(&sub_text);
                    seg_count = Some(sub_stats.0);
                    dur_secs = (sub_stats.1 > 0.0).then_some(sub_stats.1);
                    encrypted = sub_stats.2;
                    is_live = sub_stats.3;
                    probe = probe_media_playlist_health_and_bytes(
                        client,
                        &var_final_url,
                        &sub_text,
                        &var_headers,
                        encrypted,
                    )
                    .await;

                    if let Some(d) = dur_secs {
                        if !is_live {
                            for v in &mut variants {
                                if v.bandwidth > 0 {
                                    v.estimated_bytes =
                                        Some(((v.bandwidth as f64 * d) / 8.0).round() as u64);
                                }
                            }
                        }
                    }
                    if variants[0].estimated_bytes.is_none() {
                        variants[0].estimated_bytes = probe.estimated_bytes;
                    }
                }
            }
        }

        let top_est = variants
            .first()
            .and_then(|v| v.estimated_bytes)
            .or(probe.estimated_bytes);
        return Ok(InspectResponse {
            kind: "master".to_string(),
            variants,
            segment_count: seg_count,
            duration_secs: dur_secs,
            estimated_bytes: top_est,
            encrypted,
            is_live,
            content_format: probe.content_format,
            health_status: probe.health_status,
            health_note: probe.health_note,
            segments_probed: (probe.segments_probed > 0).then_some(probe.segments_probed),
            segments_healthy: (probe.segments_probed > 0).then_some(probe.segments_healthy),
            segments_broken: (probe.segments_probed > 0).then_some(probe.segments_broken),
            suggested_name,
        });
    }

    let stats = inspect_media_playlist(&text);
    let probe = if !stats.3 {
        probe_media_playlist_health_and_bytes(client, &final_url, &text, &winning_headers, stats.2).await
    } else {
        SegmentProbeSummary {
            estimated_bytes: None,
            content_format: None,
            health_status: None,
            health_note: None,
            segments_probed: 0,
            segments_healthy: 0,
            segments_broken: 0,
        }
    };
    Ok(InspectResponse {
        kind: "media".to_string(),
        variants: Vec::new(),
        segment_count: Some(stats.0),
        duration_secs: Some(stats.1),
        estimated_bytes: probe.estimated_bytes,
        encrypted: stats.2,
        is_live: stats.3,
        content_format: probe.content_format,
        health_status: probe.health_status,
        health_note: probe.health_note,
        segments_probed: (probe.segments_probed > 0).then_some(probe.segments_probed),
        segments_healthy: (probe.segments_probed > 0).then_some(probe.segments_healthy),
        segments_broken: (probe.segments_probed > 0).then_some(probe.segments_broken),
        suggested_name,
    })
}

fn parse_master_variants(base: &Url, playlist: &str) -> Vec<VariantInfo> {
    let mut variants = Vec::new();
    let lines: Vec<&str> = playlist.lines().map(str::trim).collect();
    for (i, line) in lines.iter().enumerate() {
        if !line.starts_with("#EXT-X-STREAM-INF:") {
            continue;
        }
        let attrs = &line["#EXT-X-STREAM-INF:".len()..];
        let bandwidth = extract_attr(attrs, "BANDWIDTH")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let resolution = extract_attr(attrs, "RESOLUTION");
        let codecs = extract_attr(attrs, "CODECS");

        let mut next_uri = None;
        for candidate in &lines[i + 1..] {
            if candidate.is_empty() || candidate.starts_with('#') {
                continue;
            }
            next_uri = Some(*candidate);
            break;
        }
        if let Some(uri_raw) = next_uri {
            if let Ok(resolved) = base.join(uri_raw) {
                let kbps = bandwidth / 1000;
                let label = match &resolution {
                    Some(res) if kbps > 0 => format!("{res} ({kbps} kbps)"),
                    Some(res) => res.clone(),
                    None if kbps > 0 => format!("{kbps} kbps"),
                    None => "Stream".to_string(),
                };
                variants.push(VariantInfo {
                    url: resolved.to_string(),
                    bandwidth,
                    resolution,
                    codecs,
                    label,
                    estimated_bytes: None,
                });
            }
        }
    }
    variants
}

fn inspect_media_playlist(playlist: &str) -> (usize, f64, bool, bool) {
    let mut segs = 0usize;
    let mut duration = 0.0f64;
    let mut encrypted = false;
    let mut has_endlist = false;

    for raw in playlist.lines() {
        let line = raw.trim();
        if line.starts_with("#EXTINF:") {
            segs += 1;
            let num_part = line["#EXTINF:".len()..].split(',').next().unwrap_or("");
            if let Ok(d) = num_part.trim().parse::<f64>() {
                duration += d;
            }
        } else if line.starts_with("#EXT-X-KEY:") && !line.contains("METHOD=NONE") {
            encrypted = true;
        } else if line == "#EXT-X-ENDLIST" {
            has_endlist = true;
        }
    }
    (segs, duration, encrypted, !has_endlist)
}

fn extract_attr(attrs: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let pos = attrs.find(&needle)?;
    let rest = &attrs[pos + needle.len()..];
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        Some(after_quote[..end].to_string())
    } else {
        let end = rest.find(',').unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

fn parse_byterange_spec(spec: &str, default_offset: u64) -> Option<(u64, u64)> {
    let clean = spec.trim();
    if let Some((len_s, off_s)) = clean.split_once('@') {
        let len = len_s.trim().parse::<u64>().ok()?;
        let off = off_s.trim().parse::<u64>().ok()?;
        if len == 0 {
            return None;
        }
        Some((off, off.saturating_add(len - 1)))
    } else if let Ok(len) = clean.parse::<u64>() {
        if len == 0 {
            return None;
        }
        Some((default_offset, default_offset.saturating_add(len - 1)))
    } else {
        None
    }
}

fn replace_quoted_uri(line: &str, replacement: &str) -> String {
    if let Some(pos) = line.find("URI=\"") {
        let start = pos + 5;
        if let Some(end_rel) = line[start..].find('"') {
            let mut out = String::with_capacity(line.len());
            out.push_str(&line[..start]);
            out.push_str(replacement);
            out.push_str(&line[start + end_rel..]);
            return out;
        }
    }
    line.to_string()
}

fn strip_attr(line: &str, key: &str) -> String {
    let pat = format!(",{key}=");
    if let Some(pos) = line.find(&pat) {
        let after = &line[pos + pat.len()..];
        let attr_len = if let Some(rest) = after.strip_prefix('"') {
            rest.find('"').map(|q| q + 2).unwrap_or(after.len())
        } else {
            after.find(',').unwrap_or(after.len())
        };
        let mut out = String::with_capacity(line.len());
        out.push_str(&line[..pos]);
        out.push_str(&line[pos + pat.len() + attr_len..]);
        return out;
    }
    line.to_string()
}

pub async fn run_parallel_hls_or_fallback(
    client: Client,
    download_dir: PathBuf,
    temp_root: PathBuf,
    job_id: String,
    raw_url: String,
    desired_name: Option<String>,
    allow_resume: bool,
    desired_connections: Arc<AtomicUsize>,
    rescale_notify: Arc<Notify>,
    raw_headers: Option<HashMap<String, String>>,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    on_update: impl Fn(Box<dyn FnOnce(&mut DownloadJob) + Send>) + Send + Sync + Clone + 'static,
) -> Result<DownloadOutcome, String> {
    if !wait_while_paused(&pause_flag, &cancel_flag).await {
        return Err("Cancelled by user".to_string());
    }
    let (mut active_url, mut playlist_text, mut headers, mut prefer_curl) =
        match fetch_manifest_resilient(&client, &raw_url, &raw_headers, false).await? {
            FetchedManifest::Playlist {
                final_url,
                text,
                winning_headers,
                used_curl,
                ..
            } => (final_url, text, winning_headers, used_curl),
            FetchedManifest::Direct { .. } => {
                return Err("URL did not return an HLS playlist".to_string());
            }
        };

    if playlist_text.contains("#EXT-X-STREAM-INF") {
        let mut variants = parse_master_variants(&active_url, &playlist_text);
        variants.sort_by(|a, b| b.bandwidth.cmp(&a.bandwidth));
        let chosen = variants
            .into_iter()
            .next()
            .ok_or_else(|| "Master playlist had no usable stream variants".to_string())?;
        match fetch_manifest_resilient(&client, &chosen.url, &raw_headers, false).await? {
            FetchedManifest::Playlist {
                final_url,
                text,
                winning_headers,
                used_curl,
                ..
            } => {
                active_url = final_url;
                playlist_text = text;
                headers = winning_headers;
                prefer_curl = used_curl;
            }
            FetchedManifest::Direct { .. } => {
                return Err("Variant URL did not return a valid #EXTM3U playlist".to_string());
            }
        }
    }

    if !playlist_text.trim_start().starts_with("#EXTM3U") {
        return Err("URL did not return a valid #EXTM3U playlist".to_string());
    }

    if playlist_text.contains("METHOD=SAMPLE-AES") || playlist_text.contains("skd://") {
        return Err("DRM-encrypted (SAMPLE-AES / FairPlay) stream cannot be downloaded".to_string());
    }

    let (_, _, _, is_live) = inspect_media_playlist(&playlist_text);
    if is_live {
        return run_ffmpeg_direct(
            download_dir,
            temp_root,
            job_id,
            active_url.to_string(),
            desired_name,
            raw_headers,
            cancel_flag,
            pause_flag,
            on_update,
        )
        .await;
    }

    let work_dir = temp_root.join(&job_id);
    if !allow_resume {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
    }
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|e| format!("create temp dir: {e}"))?;

    let result = execute_parallel_segments(
        &client,
        &download_dir,
        &work_dir,
        &active_url,
        &playlist_text,
        desired_name,
        allow_resume,
        desired_connections,
        rescale_notify,
        &headers,
        prefer_curl,
        &cancel_flag,
        &pause_flag,
        &on_update,
    )
    .await;

    if result.is_ok() || cancel_flag.load(Ordering::Relaxed) {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
    }
    result
}

async fn flush_resume_meta(
    meta_path: &Path,
    total_segs: usize,
    seg_ext: &str,
    is_encrypted: bool,
    total_duration_ms: u64,
    records: &HashMap<String, SegmentRecord>,
) {
    let meta = ResumeMeta {
        total_segs,
        seg_ext: seg_ext.to_string(),
        is_encrypted,
        total_duration_ms,
        segments: records.clone(),
    };
    if let Ok(raw) = serde_json::to_string(&meta) {
        let _ = write_atomic_bytes(meta_path, raw.as_bytes()).await;
    }
}

async fn execute_parallel_segments(
    client: &Client,
    download_dir: &Path,
    work_dir: &Path,
    base_url: &Url,
    playlist_text: &str,
    desired_name: Option<String>,
    allow_resume: bool,
    desired_connections: Arc<AtomicUsize>,
    rescale_notify: Arc<Notify>,
    headers: &HeaderMap,
    prefer_curl: bool,
    cancel_flag: &Arc<AtomicBool>,
    pause_flag: &Arc<AtomicBool>,
    on_update: &(impl Fn(Box<dyn FnOnce(&mut DownloadJob) + Send>) + Send + Sync + Clone + 'static),
) -> Result<DownloadOutcome, String> {
    let mut local_lines = Vec::new();
    let mut segments = Vec::new();
    let mut seg_durations: HashMap<String, f64> = HashMap::new();
    let mut key_cache: HashMap<String, String> = HashMap::new();
    let mut map_cache: HashMap<String, String> = HashMap::new();
    let mut seg_ext = "ts";
    let mut next_byterange: Option<(u64, u64)> = None;
    let mut last_byterange_end: HashMap<String, u64> = HashMap::new();
    let mut next_extinf_secs: f64 = 0.0;
    let mut cumulative_secs: f64 = 0.0;
    let mut pending_gap = false;

    for raw in playlist_text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line == "#EXT-X-GAP" {
            pending_gap = true;
            continue;
        }
        if line.starts_with("#EXTINF:") {
            let dur_part = line["#EXTINF:".len()..]
                .split(',')
                .next()
                .unwrap_or("0")
                .trim();
            if let Ok(d) = dur_part.parse::<f64>() {
                if d.is_finite() && d > 0.0 {
                    next_extinf_secs = d;
                }
            }
            if !pending_gap {
                local_lines.push(line.to_string());
            }
            continue;
        }
        if line.starts_with("#EXT-X-KEY:") {
            if let Some(uri_raw) = extract_attr(line, "URI") {
                let resolved = base_url
                    .join(&uri_raw)
                    .map_err(|e| format!("Invalid key URI: {e}"))?
                    .to_string();
                let local_key = if let Some(existing) = key_cache.get(&resolved) {
                    existing.clone()
                } else {
                    let name = format!("key_{}.key", key_cache.len());
                    let key_bytes =
                        fetch_bytes_resilient(client, &resolved, headers, prefer_curl, true, None)
                            .await
                            .map_err(|e| format!("Failed fetching AES key: {}", e.into_string()))?;
                    if key_bytes.is_empty() {
                        return Err("AES key URI returned 0 bytes".to_string());
                    }
                    if line.contains("METHOD=AES-128") && key_bytes.len() != 16 {
                        return Err(format!(
                            "AES-128 key length mismatch: expected 16 bytes, got {}",
                            key_bytes.len()
                        ));
                    }
                    write_atomic_bytes(&work_dir.join(&name), &key_bytes).await?;
                    key_cache.insert(resolved, name.clone());
                    name
                };
                local_lines.push(replace_quoted_uri(line, &local_key));
            } else {
                local_lines.push(line.to_string());
            }
            continue;
        }

        if line.starts_with("#EXT-X-MAP:") {
            seg_ext = "m4s";
            if let Some(uri_raw) = extract_attr(line, "URI") {
                let resolved = base_url
                    .join(&uri_raw)
                    .map_err(|e| format!("Invalid init map URI: {e}"))?
                    .to_string();
                let map_range = extract_attr(line, "BYTERANGE")
                    .and_then(|spec| parse_byterange_spec(&spec, 0));
                let cache_key = match map_range {
                    Some((s, e)) => format!("{resolved}#bytes={s}-{e}"),
                    None => resolved.clone(),
                };
                let local_map = if let Some(existing) = map_cache.get(&cache_key) {
                    existing.clone()
                } else {
                    let name = format!("init_{}.mp4", map_cache.len());
                    let map_bytes = fetch_bytes_resilient(
                        client,
                        &resolved,
                        headers,
                        prefer_curl,
                        true,
                        map_range,
                    )
                    .await
                    .map_err(|e| format!("Failed fetching init segment: {}", e.into_string()))?;
                    if map_bytes.is_empty() {
                        return Err("Init map URI returned 0 bytes".to_string());
                    }
                    write_atomic_bytes(&work_dir.join(&name), &map_bytes).await?;
                    map_cache.insert(cache_key, name.clone());
                    name
                };
                let rewritten = replace_quoted_uri(line, &local_map);
                local_lines.push(strip_attr(&rewritten, "BYTERANGE"));
            } else {
                local_lines.push(line.to_string());
            }
            continue;
        }

        if line.starts_with("#EXT-X-BYTERANGE:") {
            let spec = line["#EXT-X-BYTERANGE:".len()..].trim();
            if let Some((len_s, off_s)) = spec.split_once('@') {
                if let (Ok(len), Ok(off)) = (len_s.parse::<u64>(), off_s.parse::<u64>()) {
                    next_byterange = Some((len, off));
                }
            } else if let Ok(len) = spec.parse::<u64>() {
                next_byterange = Some((len, u64::MAX));
            }
            continue;
        }

        if line.starts_with('#') {
            local_lines.push(line.to_string());
            continue;
        }

        if pending_gap {
            pending_gap = false;
            let _ = next_byterange.take();
            next_extinf_secs = 0.0;
            if let Some(last) = local_lines.last() {
                if last.starts_with("#EXTINF:") {
                    local_lines.pop();
                }
            }
            continue;
        }

        let seg_url = base_url
            .join(line)
            .map_err(|e| format!("Invalid segment URI '{line}': {e}"))?
            .to_string();
        let resolved_range = if let Some((len, off)) = next_byterange.take() {
            if len == 0 {
                return Err(format!("Invalid 0-byte #EXT-X-BYTERANGE on segment {}", segments.len()));
            }
            let start = if off == u64::MAX {
                *last_byterange_end.get(&seg_url).unwrap_or(&0)
            } else {
                off
            };
            let end = start + len - 1;
            last_byterange_end.insert(seg_url.clone(), end + 1);
            Some((start, end))
        } else {
            None
        };

        let seg_dur = if next_extinf_secs > 0.0 { next_extinf_secs } else { 4.0 };
        next_extinf_secs = 0.0;
        let seg_start = cumulative_secs;
        cumulative_secs += seg_dur;

        let idx = segments.len();
        let local_name = format!("seg_{idx:06}.{seg_ext}");
        local_lines.push(local_name.clone());
        seg_durations.insert(local_name.clone(), seg_dur);
        segments.push(SegmentSpec {
            index: idx,
            url: seg_url,
            local_name,
            byte_range: resolved_range,
            start_secs: seg_start,
        });
    }

    if segments.is_empty() {
        return Err("Playlist contained 0 media segments".to_string());
    }

    let total_segs = segments.len();
    let total_duration_ms = (cumulative_secs * 1000.0).round() as u64;
    let is_encrypted = !key_cache.is_empty();
    let strip_ts_wrappers = !is_encrypted && seg_ext == "ts";
    let all_start_secs: Vec<f64> = segments.iter().map(|s| s.start_secs).collect();

    // Clean any incomplete `.part`, `.tmp`, or stale `output.mp4` before verifying resumed segments
    if let Ok(mut rd) = tokio::fs::read_dir(work_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".part") || name.ends_with(".tmp") || name == "output.mp4" {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }

    let meta_path = work_dir.join("resume_meta.json");
    let mut prev_records: HashMap<String, SegmentRecord> = HashMap::new();
    if allow_resume {
        if let Ok(raw_meta) = tokio::fs::read_to_string(&meta_path).await {
            let prev_meta: ResumeMeta = serde_json::from_str(&raw_meta).map_err(|e| {
                format!("RESUME_MISMATCH: resume metadata corrupt ({e}); click Retry to start clean")
            })?;
            let duration_mismatch = prev_meta.total_duration_ms > 0
                && total_duration_ms > 0
                && prev_meta.total_duration_ms.abs_diff(total_duration_ms) > 2500;
            if prev_meta.total_segs != total_segs
                || prev_meta.seg_ext != seg_ext
                || prev_meta.is_encrypted != is_encrypted
                || duration_mismatch
            {
                return Err(format!(
                    "RESUME_MISMATCH: Stream format or duration changed ({} {} {:.1}s -> {} {} {:.1}s)",
                    prev_meta.total_segs,
                    prev_meta.seg_ext,
                    prev_meta.total_duration_ms as f64 / 1000.0,
                    total_segs,
                    seg_ext,
                    total_duration_ms as f64 / 1000.0
                ));
            }
            prev_records = prev_meta.segments;
        }
    }

    let mut pending_map: BTreeMap<usize, SegmentSpec> = BTreeMap::new();
    let mut segment_records: HashMap<String, SegmentRecord> = HashMap::new();
    let mut pre_done = 0usize;
    let mut pre_bytes = 0u64;
    for seg in &segments {
        if allow_resume {
            let out_path = work_dir.join(&seg.local_name);
            if let Ok(raw) = tokio::fs::read(&out_path).await {
                if !raw.is_empty() {
                    let sz = raw.len() as u64;
                    let crc = crc32_bytes(&raw);
                    let valid = match prev_records.get(&seg.local_name) {
                        Some(rec) => rec.size == sz && rec.crc32 == crc,
                        None => true,
                    };
                    if valid {
                        pre_done += 1;
                        pre_bytes = pre_bytes.saturating_add(sz);
                        segment_records.insert(
                            seg.local_name.clone(),
                            SegmentRecord { size: sz, crc32: crc },
                        );
                        continue;
                    }
                }
                let _ = tokio::fs::remove_file(&out_path).await;
            }
        }
        pending_map.insert(seg.index, seg.clone());
    }
    flush_resume_meta(
        &meta_path,
        total_segs,
        seg_ext,
        is_encrypted,
        total_duration_ms,
        &segment_records,
    )
    .await;

    let mut active_target_conns = desired_connections.load(Ordering::Relaxed).clamp(1, 32);
    let init_pct = ((pre_done as f64) / (total_segs as f64)) * 95.0;
    on_update(Box::new(move |job| {
        job.status = JobStatus::Downloading;
        job.connections = active_target_conns;
        job.resolved_mode = format!("parallel ({active_target_conns}x)");
        job.segments_total = total_segs;
        job.segments_done = pre_done;
        job.segments_skipped = 0;
        job.bytes_downloaded = pre_bytes;
        job.speed_bps = 0;
        job.progress_pct = init_pct;
        job.updated_at = Utc::now().to_rfc3339();
    }));

    let mut in_flight: BTreeMap<usize, SegmentSpec> = BTreeMap::new();
    let mut delayed_retries: BTreeMap<usize, (Instant, SegmentSpec)> = BTreeMap::new();
    let mut retry_rounds: HashMap<usize, u32> = HashMap::new();
    let mut rate_limit_cooldown_until: Option<Instant> = None;
    let mut join_set: JoinSet<Result<SegmentTaskOutcome, String>> = JoinSet::new();
    let mut skipped_files = HashSet::new();
    let mut not_found_count = 0usize;
    let mut empty_skipped_count = 0usize;
    let mut gone_count = 0usize;
    let mut first_gone_err: Option<String> = None;
    let max_not_found = (total_segs / 4).max(10);
    let max_broken_total = (total_segs / 4).max(15);
    let mut done_count = pre_done;
    let mut skipped_count = 0usize;
    let mut session_bytes = 0u64;
    let mut total_bytes = pre_bytes;
    let mut saves_since_flush = 0usize;
    let start_ts = Instant::now();

    while !pending_map.is_empty() || !delayed_retries.is_empty() || !in_flight.is_empty() {
        if cancel_flag.load(Ordering::Relaxed) {
            join_set.abort_all();
            flush_resume_meta(
                &meta_path,
                total_segs,
                seg_ext,
                is_encrypted,
                total_duration_ms,
                &segment_records,
            )
            .await;
            return Err("Cancelled by user".to_string());
        }

        let now = Instant::now();
        if !pause_flag.load(Ordering::Relaxed) && !delayed_retries.is_empty() {
            let ready_indices: Vec<usize> = delayed_retries
                .iter()
                .filter_map(|(&idx, (ready_at, _))| (*ready_at <= now).then_some(idx))
                .collect();
            for idx in ready_indices {
                if let Some((_, seg)) = delayed_retries.remove(&idx) {
                    pending_map.insert(idx, seg);
                }
            }
        }

        let target_conns = desired_connections.load(Ordering::SeqCst).clamp(1, 32);
        if target_conns != active_target_conns {
            active_target_conns = target_conns;
            on_update(Box::new(move |job| {
                job.connections = target_conns;
                job.resolved_mode = format!("parallel ({target_conns}x)");
                job.updated_at = Utc::now().to_rfc3339();
            }));
        }

        let dispatch_cap = if rate_limit_cooldown_until.is_some_and(|until| now < until) {
            (target_conns / 2).max(1)
        } else {
            rate_limit_cooldown_until = None;
            target_conns
        };

        if !pause_flag.load(Ordering::Relaxed) {
            while in_flight.len() < dispatch_cap && !pending_map.is_empty() {
                let frontier_idx = in_flight
                    .keys()
                    .next()
                    .copied()
                    .or_else(|| pending_map.keys().next().copied())
                    .unwrap_or(0);
                let frontier_start = all_start_secs.get(frontier_idx).copied().unwrap_or(0.0);

                let Some((&next_idx, next_seg)) = pending_map.iter().next() else {
                    break;
                };
                let within_lookahead = (next_seg.start_secs - frontier_start) <= PLAYBACK_LOOKAHEAD_SECS
                    || next_idx < frontier_idx.saturating_add(dispatch_cap)
                    || in_flight.is_empty();
                if !within_lookahead {
                    break;
                }

                let seg = pending_map.remove(&next_idx).unwrap();
                let round_num = retry_rounds.get(&seg.index).copied().unwrap_or(0);
                in_flight.insert(seg.index, seg.clone());

                let c = client.clone();
                let h = headers.clone();
                let out_path = work_dir.join(&seg.local_name);
                let cancel = cancel_flag.clone();
                let pause = pause_flag.clone();

                join_set.spawn(async move {
                    let mut last_err = String::new();
                    let in_worker_attempts = if round_num == 0 { 3 } else { 4 };
                    for attempt in 0..in_worker_attempts {
                        if !wait_while_paused(&pause, &cancel).await {
                            return Err("Cancelled by user".to_string());
                        }
                        let try_curl = prefer_curl || attempt >= 1 || round_num >= 1;
                        match fetch_bytes_resilient(
                            &c,
                            &seg.url,
                            &h,
                            prefer_curl,
                            try_curl,
                            seg.byte_range,
                        )
                        .await
                        {
                            Ok(b) => {
                                if strip_ts_wrappers {
                                    match strip_disguised_image_wrapper(&b) {
                                        Some(clean) if !clean.is_empty() => {
                                            let sz = clean.len() as u64;
                                            let crc = crc32_bytes(clean);
                                            write_atomic_bytes(&out_path, clean)
                                                .await
                                                .map_err(|e| format!("seg {}: {e}", seg.index))?;
                                            return Ok(SegmentTaskOutcome::Saved {
                                                index: seg.index,
                                                local_name: seg.local_name,
                                                size: sz,
                                                crc32: crc,
                                            });
                                        }
                                        _ => {
                                            last_err = format!(
                                                "seg {}: empty/image-wrapper response ({} B)",
                                                seg.index,
                                                b.len()
                                            );
                                            if attempt + 1 < in_worker_attempts && b.len() > 256 {
                                                tokio::time::sleep(Duration::from_millis(
                                                    400 * (attempt as u64 + 1),
                                                ))
                                                .await;
                                                continue;
                                            }
                                            if attempt == 0 && b.len() <= 256 {
                                                tokio::time::sleep(Duration::from_millis(450)).await;
                                                continue;
                                            }
                                            return Ok(SegmentTaskOutcome::SoftFail {
                                                index: seg.index,
                                                local_name: seg.local_name.clone(),
                                                outcome: SkipOutcome::EmptyPlaceholder {
                                                    raw_len: b.len(),
                                                },
                                                err: last_err,
                                            });
                                        }
                                    }
                                } else {
                                    let sz = b.len() as u64;
                                    let crc = crc32_bytes(&b);
                                    write_atomic_bytes(&out_path, &b)
                                        .await
                                        .map_err(|e| format!("seg {}: {e}", seg.index))?;
                                    return Ok(SegmentTaskOutcome::Saved {
                                        index: seg.index,
                                        local_name: seg.local_name,
                                        size: sz,
                                        crc32: crc,
                                    });
                                }
                            }
                            Err(FetchBytesError::Gone(e)) => {
                                return Ok(SegmentTaskOutcome::Gone {
                                    index: seg.index,
                                    err: format!("seg {}: {e}", seg.index),
                                });
                            }
                            Err(FetchBytesError::NotFound(e)) => {
                                last_err = format!("seg {}: {e}", seg.index);
                                if attempt + 1 >= in_worker_attempts {
                                    return Ok(SegmentTaskOutcome::SoftFail {
                                        index: seg.index,
                                        local_name: seg.local_name.clone(),
                                        outcome: SkipOutcome::NotFound,
                                        err: last_err,
                                    });
                                }
                            }
                            Err(FetchBytesError::Fatal(e)) => {
                                last_err = format!("seg {}: {e}", seg.index);
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(450 * (attempt as u64 + 1))).await;
                    }

                    Ok(SegmentTaskOutcome::RetryableFatal {
                        index: seg.index,
                        err: last_err,
                    })
                });
            }
        }

        let next_retry_sleep = if !pause_flag.load(Ordering::Relaxed) {
            delayed_retries
                .values()
                .map(|(at, _)| *at)
                .min()
                .map(|at| at.saturating_duration_since(Instant::now()).max(Duration::from_millis(50)))
        } else {
            None
        };

        let joined_outcome = match next_retry_sleep {
            Some(wait_dur) => tokio::select! {
                Some(res) = join_set.join_next(), if !in_flight.is_empty() => Some(res),
                _ = rescale_notify.notified() => None,
                _ = tokio::time::sleep(wait_dur) => None,
            },
            None => tokio::select! {
                Some(res) = join_set.join_next(), if !in_flight.is_empty() => Some(res),
                _ = rescale_notify.notified() => None,
                _ = tokio::time::sleep(Duration::from_millis(500)), if in_flight.is_empty() => None,
            },
        };

        let Some(res) = joined_outcome else {
            continue;
        };

        match res {
            Ok(Ok(SegmentTaskOutcome::Saved {
                index,
                local_name,
                size,
                crc32,
            })) => {
                in_flight.remove(&index);
                retry_rounds.remove(&index);
                segment_records.insert(local_name, SegmentRecord { size, crc32 });
                done_count += 1;
                session_bytes = session_bytes.saturating_add(size);
                total_bytes = total_bytes.saturating_add(size);
                saves_since_flush += 1;
                if saves_since_flush >= 5 {
                    saves_since_flush = 0;
                    flush_resume_meta(
                        &meta_path,
                        total_segs,
                        seg_ext,
                        is_encrypted,
                        total_duration_ms,
                        &segment_records,
                    )
                    .await;
                }

                let elapsed = start_ts.elapsed().as_secs_f64().max(0.1);
                let speed = (session_bytes as f64 / elapsed) as u64;
                let pct = (((done_count + skipped_count) as f64) / (total_segs as f64)) * 95.0;
                on_update(Box::new(move |job| {
                    job.segments_done = done_count;
                    job.segments_skipped = skipped_count;
                    job.bytes_downloaded = total_bytes;
                    job.speed_bps = speed;
                    job.progress_pct = pct;
                    job.updated_at = Utc::now().to_rfc3339();
                }));
            }
            Ok(Ok(SegmentTaskOutcome::RetryableFatal { index, err })) => {
                let Some(seg) = in_flight.remove(&index) else {
                    continue;
                };
                let rounds_done = retry_rounds.get(&index).copied().unwrap_or(0);
                if rounds_done < max_retry_rounds(SegmentFailKind::Fatal) {
                    let delay_ms = segment_retry_delay_ms(rounds_done);
                    retry_rounds.insert(index, rounds_done + 1);
                    delayed_retries.insert(index, (Instant::now() + Duration::from_millis(delay_ms), seg));
                    rate_limit_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                } else {
                    join_set.abort_all();
                    flush_resume_meta(
                        &meta_path,
                        total_segs,
                        seg_ext,
                        is_encrypted,
                        total_duration_ms,
                        &segment_records,
                    )
                    .await;
                    return Err(format!(
                        "{err} (failed after {} retry rounds; {done_count}/{total_segs} saved)",
                        rounds_done + 1
                    ));
                }
            }
            Ok(Ok(SegmentTaskOutcome::SoftFail {
                index,
                local_name,
                outcome,
                err: _err,
            })) => {
                let Some(seg) = in_flight.remove(&index) else {
                    continue;
                };
                let fail_kind = match outcome {
                    SkipOutcome::NotFound => SegmentFailKind::NotFound,
                    SkipOutcome::EmptyPlaceholder { raw_len } => {
                        SegmentFailKind::EmptyPlaceholder { raw_len }
                    }
                };
                let rounds_done = retry_rounds.get(&index).copied().unwrap_or(0);
                if rounds_done < max_retry_rounds(fail_kind) {
                    let delay_ms = segment_retry_delay_ms(rounds_done);
                    retry_rounds.insert(index, rounds_done + 1);
                    delayed_retries.insert(index, (Instant::now() + Duration::from_millis(delay_ms), seg));
                    if matches!(fail_kind, SegmentFailKind::NotFound) {
                        rate_limit_cooldown_until = Some(Instant::now() + Duration::from_secs(5));
                    }
                    continue;
                }

                retry_rounds.remove(&index);
                skipped_files.insert(local_name);
                skipped_count += 1;
                if matches!(outcome, SkipOutcome::NotFound) {
                    not_found_count += 1;
                } else {
                    empty_skipped_count += 1;
                }
                let settled = done_count + skipped_count;
                let high_early_failure_rate =
                    settled >= 30 && skipped_count >= 12 && skipped_count * 5 >= settled * 2;
                if not_found_count > max_not_found
                    || skipped_count > max_broken_total
                    || high_early_failure_rate
                {
                    join_set.abort_all();
                    flush_resume_meta(
                        &meta_path,
                        total_segs,
                        seg_ext,
                        is_encrypted,
                        total_duration_ms,
                        &segment_records,
                    )
                    .await;
                    return Err(format!(
                        "Too many broken segments ({skipped_count} / {total_segs}: {not_found_count} HTTP 404, {empty_skipped_count} empty/placeholder after retries)"
                    ));
                }
                let pct = (((done_count + skipped_count) as f64) / (total_segs as f64)) * 95.0;
                on_update(Box::new(move |job| {
                    job.segments_done = done_count;
                    job.segments_skipped = skipped_count;
                    job.progress_pct = pct;
                    job.updated_at = Utc::now().to_rfc3339();
                }));
            }
            Ok(Ok(SegmentTaskOutcome::Gone { index, err })) => {
                in_flight.remove(&index);
                gone_count += 1;
                if first_gone_err.is_none() {
                    first_gone_err = Some(err);
                }
                if gone_count >= 3 {
                    join_set.abort_all();
                    flush_resume_meta(
                        &meta_path,
                        total_segs,
                        seg_ext,
                        is_encrypted,
                        total_duration_ms,
                        &segment_records,
                    )
                    .await;
                    return Err(format!(
                        "Signed stream URL expired (HTTP 410 Gone at {}; {done_count}/{total_segs} segments saved)",
                        first_gone_err.as_deref().unwrap_or("segment")
                    ));
                }
            }
            Ok(Err(e)) => {
                join_set.abort_all();
                flush_resume_meta(
                    &meta_path,
                    total_segs,
                    seg_ext,
                    is_encrypted,
                    total_duration_ms,
                    &segment_records,
                )
                .await;
                return Err(e);
            }
            Err(e) => {
                join_set.abort_all();
                flush_resume_meta(
                    &meta_path,
                    total_segs,
                    seg_ext,
                    is_encrypted,
                    total_duration_ms,
                    &segment_records,
                )
                .await;
                return Err(format!("Segment worker panic: {e}"));
            }
        }
    }

    flush_resume_meta(
        &meta_path,
        total_segs,
        seg_ext,
        is_encrypted,
        total_duration_ms,
        &segment_records,
    )
    .await;

    if gone_count > 0 {
        return Err(format!(
            "Signed stream URL expired (HTTP 410 Gone on {gone_count} segment(s); {done_count}/{total_segs} saved)"
        ));
    }

    if skipped_files.len() >= total_segs {
        return Err("All segments were missing or empty".to_string());
    }

    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Cancelled by user".to_string());
    }

    // Pre-merge byte & CRC32 integrity audit across all 0..total_segs
    let mut verified_seg_count = 0usize;
    let mut verified_seg_bytes = 0u64;
    let mut expected_kept_secs = 0.0f64;
    for seg in &segments {
        if skipped_files.contains(&seg.local_name) {
            continue;
        }
        expected_kept_secs += seg_durations.get(&seg.local_name).copied().unwrap_or(0.0);
        let seg_path = work_dir.join(&seg.local_name);
        let rec = segment_records.get(&seg.local_name).ok_or_else(|| {
            format!("Pre-merge integrity error: missing record for {}", seg.local_name)
        })?;
        let raw = tokio::fs::read(&seg_path).await.map_err(|e| {
            format!("Pre-merge integrity error reading {}: {e}", seg.local_name)
        })?;
        if raw.len() as u64 != rec.size || crc32_bytes(&raw) != rec.crc32 {
            let _ = tokio::fs::remove_file(&seg_path).await;
            return Err(format!(
                "Segment {} failed pre-merge CRC32/size check (removed for safe resume)",
                seg.local_name
            ));
        }
        verified_seg_count += 1;
        verified_seg_bytes = verified_seg_bytes.saturating_add(rec.size);
    }

    if verified_seg_count + skipped_files.len() != total_segs {
        return Err(format!(
            "Pre-merge count mismatch: {} saved + {} skipped != {} total segments",
            verified_seg_count,
            skipped_files.len(),
            total_segs
        ));
    }

    let local_m3u8_path = work_dir.join("local.m3u8");
    let playlist_body = rewrite_playlist_without_skipped(&local_lines, &skipped_files);
    write_atomic_bytes(&local_m3u8_path, playlist_body.as_bytes()).await?;

    on_update(Box::new(|job| {
        job.status = JobStatus::Muxing;
        job.progress_pct = 96.0;
        job.updated_at = Utc::now().to_rfc3339();
    }));

    let desired_base = desired_name.as_deref().unwrap_or_else(|| {
        base_url
            .path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|s| !s.is_empty())
            .unwrap_or("video")
    });
    let final_name = unique_filename(download_dir, &sanitize_filename(desired_base, ".mp4"));
    let tmp_mp4 = work_dir.join("output.mp4");

    remux_local_m3u8(&local_m3u8_path, &tmp_mp4).await?;

    let (stream_summary, probed_duration) = probe_media_streams(&tmp_mp4).await?;
    if expected_kept_secs > 15.0 {
        if let Some(actual_dur) = probed_duration {
            if (expected_kept_secs - actual_dur) > (expected_kept_secs * 0.12).max(15.0) {
                return Err(format!(
                    "Post-merge completeness check failed: muxed duration {:.1}s is much shorter than expected {:.1}s",
                    actual_dur, expected_kept_secs
                ));
            }
        }
    }

    let final_path = download_dir.join(&final_name);
    if tokio::fs::rename(&tmp_mp4, &final_path).await.is_err() {
        tokio::fs::copy(&tmp_mp4, &final_path)
            .await
            .map_err(|e| format!("move final mp4: {e}"))?;
    }

    let (final_size, crc32_hex, sha256_hex) = compute_file_hashes(&final_path).await?;
    Ok(DownloadOutcome {
        file_name: final_name,
        file_size: final_size,
        crc32: Some(crc32_hex),
        sha256: Some(sha256_hex),
        verified_bytes: Some(verified_seg_bytes),
        verified_streams: Some(format!(
            "{stream_summary} · {verified_seg_count}/{total_segs} segs CRC-OK"
        )),
    })
}

async fn remux_local_m3u8(m3u8_path: &Path, out_mp4: &Path) -> Result<(), String> {
    let first = Command::new("ffmpeg")
        .arg("-y")
        .arg("-allowed_extensions")
        .arg("ALL")
        .arg("-i")
        .arg(m3u8_path)
        .arg("-map")
        .arg("0:v?")
        .arg("-map")
        .arg("0:a?")
        .arg("-dn")
        .arg("-sn")
        .arg("-c")
        .arg("copy")
        .arg("-bsf:a")
        .arg("aac_adtstoasc")
        .arg("-movflags")
        .arg("+faststart")
        .arg(out_mp4)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("Failed to start ffmpeg: {e}"))?;

    if first.status.success() {
        return Ok(());
    }

    // Fallback without aac_adtstoasc (for fMP4 / non-ADTS audio)
    let second = Command::new("ffmpeg")
        .arg("-y")
        .arg("-allowed_extensions")
        .arg("ALL")
        .arg("-i")
        .arg(m3u8_path)
        .arg("-map")
        .arg("0:v?")
        .arg("-map")
        .arg("0:a?")
        .arg("-dn")
        .arg("-sn")
        .arg("-c")
        .arg("copy")
        .arg("-movflags")
        .arg("+faststart")
        .arg(out_mp4)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("Failed to start ffmpeg fallback: {e}"))?;

    if second.status.success() {
        return Ok(());
    }

    let err_tail = String::from_utf8_lossy(&second.stderr);
    let snippet: String = err_tail.chars().rev().take(400).collect::<String>().chars().rev().collect();
    Err(format!("ffmpeg remux failed: {snippet}"))
}

pub async fn run_ffmpeg_direct(
    download_dir: PathBuf,
    temp_root: PathBuf,
    job_id: String,
    raw_url: String,
    desired_name: Option<String>,
    raw_headers: Option<HashMap<String, String>>,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    on_update: impl Fn(Box<dyn FnOnce(&mut DownloadJob) + Send>) + Send + Sync + Clone + 'static,
) -> Result<DownloadOutcome, String> {
    let validated = validate_public_url(&raw_url).await?;
    let headers = sanitize_headers(&raw_headers);

    let mut hdr_str = String::new();
    for (k, v) in headers.iter() {
        if let Ok(val) = v.to_str() {
            hdr_str.push_str(&format!("{}: {}\r\n", k.as_str(), val));
        }
    }

    let work_dir = temp_root.join(&job_id);
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|e| format!("create temp dir: {e}"))?;
    let tmp_mp4 = work_dir.join("direct.mp4");

    let desired_base = desired_name.as_deref().unwrap_or_else(|| {
        validated
            .path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|s| !s.is_empty())
            .unwrap_or("video")
    });
    let final_name = unique_filename(&download_dir, &sanitize_filename(desired_base, ".mp4"));

    on_update(Box::new(|job| {
        job.status = JobStatus::Downloading;
        job.resolved_mode = "ffmpeg".to_string();
        job.updated_at = Utc::now().to_rfc3339();
    }));

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y")
        .arg("-reconnect")
        .arg("1")
        .arg("-reconnect_streamed")
        .arg("1")
        .arg("-reconnect_delay_max")
        .arg("5");
    if !hdr_str.is_empty() {
        cmd.arg("-headers").arg(&hdr_str);
    }
    cmd.arg("-i")
        .arg(validated.as_str())
        .arg("-map")
        .arg("0:v?")
        .arg("-map")
        .arg("0:a?")
        .arg("-dn")
        .arg("-sn")
        .arg("-c")
        .arg("copy")
        .arg("-bsf:a")
        .arg("aac_adtstoasc")
        .arg("-movflags")
        .arg("+faststart")
        .arg("-progress")
        .arg("pipe:1")
        .arg(&tmp_mp4)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning ffmpeg: {e}"))?;

    let stdout = child.stdout.take();
    let cancel_watch = cancel_flag.clone();
    let updater = on_update.clone();

    let progress_task = tokio::spawn(async move {
        if let Some(out) = stdout {
            let mut lines = BufReader::new(out).lines();
            let started = Instant::now();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(sz_s) = line.strip_prefix("total_size=") {
                    if let Ok(sz) = sz_s.trim().parse::<u64>() {
                        let elapsed = started.elapsed().as_secs_f64().max(0.2);
                        let speed = (sz as f64 / elapsed) as u64;
                        updater(Box::new(move |job| {
                            job.bytes_downloaded = sz;
                            job.speed_bps = speed;
                            job.updated_at = Utc::now().to_rfc3339();
                        }));
                    }
                }
            }
        }
    });

    #[cfg(unix)]
    let child_pid = child.id();
    let mut was_paused = false;
    let status = loop {
        if cancel_watch.load(Ordering::Relaxed) {
            #[cfg(unix)]
            if was_paused {
                if let Some(pid) = child_pid {
                    let _ = std::process::Command::new("kill")
                        .args(["-CONT", &pid.to_string()])
                        .status();
                }
            }
            let _ = child.kill().await;
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err("Cancelled by user".to_string());
        }
        let want_pause = pause_flag.load(Ordering::Relaxed);
        if want_pause != was_paused {
            was_paused = want_pause;
            #[cfg(unix)]
            if let Some(pid) = child_pid {
                let sig = if want_pause { "-STOP" } else { "-CONT" };
                let _ = std::process::Command::new("kill")
                    .args([sig, &pid.to_string()])
                    .status();
            }
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => tokio::time::sleep(Duration::from_millis(400)).await,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&work_dir).await;
                return Err(format!("wait ffmpeg failed: {e}"));
            }
        }
    };
    let _ = progress_task.await;

    if !status.success() {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return Err(format!("ffmpeg exited with status {status}"));
    }

    let final_path = download_dir.join(&final_name);
    if tokio::fs::rename(&tmp_mp4, &final_path).await.is_err() {
        tokio::fs::copy(&tmp_mp4, &final_path)
            .await
            .map_err(|e| format!("move final mp4: {e}"))?;
    }
    let _ = tokio::fs::remove_dir_all(&work_dir).await;
    let stream_summary = probe_media_streams(&final_path).await.ok().map(|(s, _)| s);
    let (final_size, crc32_hex, sha256_hex) = compute_file_hashes(&final_path).await?;
    Ok(DownloadOutcome {
        file_name: final_name,
        file_size: final_size,
        crc32: Some(crc32_hex),
        sha256: Some(sha256_hex),
        verified_bytes: Some(final_size),
        verified_streams: stream_summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crc32_known_vector() {
        assert_eq!(crc32_bytes(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_bytes(b""), 0x0000_0000);

        // Cross-check slicing-by-8 (single-shot and arbitrary chunk splits) against bit-by-bit.
        fn ref_crc32(data: &[u8]) -> u32 {
            let mut crc: u32 = !0;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }
        let data: Vec<u8> = (0..1024usize).map(|i| ((i * 37) ^ (i >> 3)) as u8).collect();
        for len in 0..=64 {
            assert_eq!(crc32_bytes(&data[..len]), ref_crc32(&data[..len]));
        }
        let expected = ref_crc32(&data);
        assert_eq!(crc32_bytes(&data), expected);
        let mut inc = 0u32;
        for chunk in data.chunks(13) {
            inc = crc32_update(inc, chunk);
        }
        assert_eq!(inc, expected);
    }

    #[test]
    fn test_byterange_validation_and_200_slice() {
        let full = vec![10u8, 11, 12, 13, 14, 15, 16, 17, 18, 19];
        // Server returns 200 full file despite Range: bytes=2-5 -> must extract exact 4 bytes [12, 13, 14, 15]
        let sliced = validate_and_slice_range(
            StatusCode::OK,
            full,
            Some((2, 5)),
            None,
        )
        .unwrap();
        assert_eq!(sliced, vec![12, 13, 14, 15]);

        // Server returns 206 matching length -> OK
        let p206 = validate_and_slice_range(
            StatusCode::PARTIAL_CONTENT,
            vec![12, 13, 14, 15],
            Some((2, 5)),
            Some(4),
        )
        .unwrap();
        assert_eq!(p206, vec![12, 13, 14, 15]);

        // Server returns 206 wrong length -> Err
        assert!(validate_and_slice_range(
            StatusCode::PARTIAL_CONTENT,
            vec![12, 13],
            Some((2, 5)),
            None,
        )
        .is_err());

        // Truncated full transfer -> Err
        assert!(validate_and_slice_range(
            StatusCode::OK,
            vec![1, 2, 3],
            None,
            Some(10),
        )
        .is_err());
    }

    #[test]
    fn test_strip_attr_and_parse_byterange() {
        let line = r#"#EXT-X-MAP:URI="init_0.mp4",BYTERANGE="720@0""#;
        assert_eq!(strip_attr(line, "BYTERANGE"), r#"#EXT-X-MAP:URI="init_0.mp4""#);
        assert_eq!(parse_byterange_spec("720@0", 0), Some((0, 719)));
        assert_eq!(parse_byterange_spec("100", 500), Some((500, 599)));
    }

    #[test]
    fn test_disguised_png_wrapper_2_packet_ts_and_decoy() {
        // 70-byte PNG wrapper + 2 TS packets (376 bytes)
        let mut buf = b"\x89PNG\r\n\x1a\n".to_vec();
        buf.resize(70, 0xAA);
        let mut ts = vec![0u8; 376];
        ts[0] = 0x47;
        ts[188] = 0x47;
        buf.extend_from_slice(&ts);
        let stripped = strip_disguised_image_wrapper(&buf).unwrap();
        assert_eq!(stripped.len(), 376);
        assert_eq!(stripped[0], 0x47);

        // Pure small PNG decoy -> None
        let mut decoy = b"\x89PNG\r\n\x1a\n".to_vec();
        decoy.resize(120, 0x00);
        assert!(strip_disguised_image_wrapper(&decoy).is_none());
    }

    #[test]
    fn test_retry_budgets_and_backoff() {
        assert_eq!(max_retry_rounds(SegmentFailKind::Fatal), 8);
        assert_eq!(max_retry_rounds(SegmentFailKind::NotFound), 6);
        assert_eq!(max_retry_rounds(SegmentFailKind::EmptyPlaceholder { raw_len: 70 }), 2);
        assert_eq!(max_retry_rounds(SegmentFailKind::EmptyPlaceholder { raw_len: 1024 }), 4);
        assert!(segment_retry_delay_ms(0) < segment_retry_delay_ms(3));
        assert!(segment_retry_delay_ms(3) <= segment_retry_delay_ms(7));
    }

    #[test]
    fn test_rewrite_playlist_discontinuity() {
        let lines = vec![
            "#EXTM3U".into(),
            "#EXTINF:4.0,".into(),
            "seg_000000.ts".into(),
            "#EXTINF:4.0,".into(),
            "seg_000001.ts".into(),
            "#EXTINF:4.0,".into(),
            "seg_000002.ts".into(),
            "#EXT-X-ENDLIST".into(),
        ];
        let mut skip = std::collections::HashSet::new();
        skip.insert("seg_000001.ts".to_string());
        let out = rewrite_playlist_without_skipped(&lines, &skip);
        assert!(out.contains("seg_000000.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\nseg_000002.ts"));
        assert!(!out.contains("seg_000001.ts"));
    }

    #[test]
    fn test_content_magic_and_segment_health_detection() {
        assert_eq!(detect_container_magic(b"  #EXTM3U\n#EXT-X-TARGETDURATION:10"), Some("hls"));
        assert_eq!(detect_container_magic(b"\x00\x00\x00\x18ftypisom\x00\x00"), Some("mp4"));
        assert_eq!(detect_container_magic(b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81"), Some("webm"));
        assert_eq!(detect_container_magic(b"<!DOCTYPE html><html>"), Some("html"));
        assert_eq!(detect_container_magic(b"{\"code\":4404,\"error\":\"get resource\"}"), Some("json"));

        // Raw TS packets disguised inside a 70B PNG wrapper
        let mut wrapped = b"\x89PNG\r\n\x1a\n".to_vec();
        wrapped.resize(70, 0x00);
        let mut ts = vec![0u8; 376];
        ts[0] = 0x47;
        ts[188] = 0x47;
        wrapped.extend_from_slice(&ts);
        assert_eq!(detect_container_magic(&wrapped), Some("mpegts-in-image"));
        assert!(matches!(
            classify_segment_sample_bytes(StatusCode::OK, &wrapped, Some(3_000_000), false),
            SampleProbeResult::Healthy { fmt: "hls-mpegts (image wrapper)", .. }
        ));

        // Bare 70B PNG decoy must be rejected as broken
        let mut decoy = b"\x89PNG\r\n\x1a\n".to_vec();
        decoy.resize(70, 0x00);
        assert_eq!(detect_container_magic(&decoy), Some("image"));
        assert!(matches!(
            classify_segment_sample_bytes(StatusCode::OK, &decoy, Some(70), false),
            SampleProbeResult::Broken { reason: "empty image decoy" }
        ));

        // Disguised .woff2 raw MPEG-TS must pass cleanly
        let mut woff_ts = vec![0u8; 376];
        woff_ts[0] = 0x47;
        woff_ts[188] = 0x47;
        assert_eq!(detect_container_magic(&woff_ts), Some("mpegts"));
        assert!(matches!(
            classify_segment_sample_bytes(StatusCode::OK, &woff_ts, Some(2_800_000), false),
            SampleProbeResult::Healthy { fmt: "hls-mpegts", .. }
        ));
    }
}
