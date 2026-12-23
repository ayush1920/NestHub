use crate::fs_ops::resolve_safe_rel_path;
use crate::hls::{compute_file_hashes, probe_media_streams};
use crate::models::{DownloadJob, DownloadOutcome, JobStatus};
use crate::ssrf::{
    ensure_filename_extension, infer_filename_extension, is_magnet_uri, is_metalink_url,
    is_torrent_url, magnet_display_name, resolve_redirect_url, sanitize_filename, sanitize_headers,
    validate_public_url,
};
use base64::{engine::general_purpose::STANDARD as B64STD, Engine as _};
use chrono::Utc;
use reqwest::{
    header::{HeaderMap, ORIGIN, REFERER},
    Client,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Notify;

pub const MAX_TORRENT_UPLOAD_BYTES: usize = 16 * 1024 * 1024;

const ARIA2_TASK_KEYS: &[&str] = &[
    "gid",
    "status",
    "totalLength",
    "completedLength",
    "uploadLength",
    "downloadSpeed",
    "uploadSpeed",
    "connections",
    "numSeeders",
    "seeder",
    "dir",
    "errorCode",
    "errorMessage",
    "files",
    "bittorrent",
    "infoHash",
    "followedBy",
    "following",
    "numPieces",
    "pieceLength",
    "verifiedLength",
    "verifyIntegrityPending",
];

const SAFE_GLOBAL_OPTIONS: &[&str] = &[
    "max-concurrent-downloads",
    "max-overall-download-limit",
    "max-overall-upload-limit",
    "max-connection-per-server",
    "split",
    "min-split-size",
    "max-tries",
    "retry-wait",
    "enable-http-keep-alive",
    "content-disposition-default-utf8",
    "remote-time",
    "continue",
    "auto-file-renaming",
    "allow-overwrite",
    "file-allocation",
    "enable-dht",
    "enable-dht6",
    "enable-peer-exchange",
    "bt-enable-lpd",
    "bt-max-peers",
    "bt-request-peer-speed-limit",
    "bt-save-metadata",
    "bt-load-saved-metadata",
    "bt-stop-timeout",
    "follow-torrent",
    "seed-time",
    "seed-ratio",
    "bt-detach-seed-only",
    "bt-require-crypto",
    "bt-min-crypto-level",
    "bt-tracker",
    "bt-exclude-tracker",
    "rpc-max-request-size",
    "user-agent",
    "listen-port",
    "dht-listen-port",
];

const MUTABLE_GLOBAL_OPTIONS: &[&str] = &[
    "max-concurrent-downloads",
    "max-overall-download-limit",
    "max-overall-upload-limit",
    "max-connection-per-server",
    "split",
    "min-split-size",
    "max-tries",
    "retry-wait",
    "enable-http-keep-alive",
    "content-disposition-default-utf8",
    "remote-time",
    "continue",
    "auto-file-renaming",
    "allow-overwrite",
    "file-allocation",
    "bt-max-peers",
    "bt-request-peer-speed-limit",
    "bt-save-metadata",
    "bt-load-saved-metadata",
    "bt-stop-timeout",
    "follow-torrent",
    "seed-time",
    "seed-ratio",
    "bt-detach-seed-only",
    "bt-require-crypto",
    "bt-min-crypto-level",
    "bt-tracker",
    "bt-exclude-tracker",
    "user-agent",
];

const MUTABLE_TASK_OPTIONS: &[&str] = &[
    "split",
    "max-connection-per-server",
    "min-split-size",
    "max-download-limit",
    "max-upload-limit",
    "bt-max-peers",
    "bt-request-peer-speed-limit",
    "bt-stop-timeout",
    "bt-prioritize-piece",
    "bt-remove-unselected-file",
    "seed-time",
    "seed-ratio",
    "select-file",
    "enable-http-keep-alive",
    "header",
    "referer",
    "user-agent",
];

const BLOCKED_RPC_OPTION_PREFIXES: &[&str] = &[
    "on-download-",
    "on-bt-download-",
    "rpc-",
    "input-file",
    "save-session",
    "log",
    "dht-file-path",
    "netrc-path",
    "load-cookies",
    "save-cookies",
];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Aria2TaskOptions {
    pub seed_time: Option<f64>,
    pub seed_ratio: Option<f64>,
    pub select_file: Option<String>,
    pub sequential: Option<bool>,
    pub pause: Option<bool>,
    pub pause_metadata: Option<bool>,
    pub max_download_limit: Option<String>,
    pub max_upload_limit: Option<String>,
    pub bt_max_peers: Option<usize>,
    pub enable_http_keep_alive: Option<bool>,
    pub bt_save_metadata: Option<bool>,
}

pub fn aria2_error_hint(code: &str, msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("status=403") {
        return "HTTP 403 Forbidden (site blocked request, expired link, or cross-domain TLS/header mismatch)".to_string();
    }
    if lower.contains("status=404") {
        return "HTTP 404 Not Found (file removed or URL incorrect)".to_string();
    }
    if lower.contains("status=410") {
        return "HTTP 410 Gone (signed download link expired)".to_string();
    }
    if lower.contains("status=429") {
        return "HTTP 429 Too Many Requests (rate limited by server)".to_string();
    }
    match code.trim() {
        "0" => String::new(),
        "1" => "Unknown error".to_string(),
        "2" => "Connection timed out".to_string(),
        "3" => "Resource not found (404)".to_string(),
        "4" => "Too many resource-not-found responses".to_string(),
        "5" => "Download aborted (speed dropped below limit)".to_string(),
        "6" => "Network problem occurred".to_string(),
        "7" => "Unfinished downloads remained".to_string(),
        "8" => "Remote server does not support resume".to_string(),
        "9" => "Not enough disk space available".to_string(),
        "10" => "Piece length differs from .aria2 control file".to_string(),
        "11" => "Duplicate download target".to_string(),
        "12" => "Same info-hash torrent is already downloading".to_string(),
        "13" => "File already exists (auto-renaming disabled)".to_string(),
        "14" => "Renaming output file failed".to_string(),
        "15" => "Could not open existing file".to_string(),
        "16" => "Could not create or truncate file".to_string(),
        "17" => "File I/O error".to_string(),
        "18" => "Could not create directory".to_string(),
        "19" => "DNS resolution failed".to_string(),
        "20" => "Could not parse Metalink document".to_string(),
        "21" => "FTP command failed".to_string(),
        "22" => "HTTP response error (check status code / headers)".to_string(),
        "23" => "Too many redirects".to_string(),
        "24" => "HTTP authorization failed (401)".to_string(),
        "25" => "Could not parse bencoded .torrent file".to_string(),
        "26" => "Corrupted or missing field in .torrent file".to_string(),
        "27" => "Bad magnet URI".to_string(),
        "28" => "Bad or unrecognized aria2 option".to_string(),
        "29" => "Remote server overloaded or temporarily unavailable (503)".to_string(),
        "30" => "Could not parse JSON-RPC request".to_string(),
        "32" => "Checksum validation failed".to_string(),
        _ => String::new(),
    }
}

pub(crate) async fn aria2_rpc(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    id: &str,
    method: &str,
    params: Vec<Value>,
) -> Result<Value, String> {
    let mut full_params = Vec::with_capacity(params.len() + 1);
    if !rpc_secret.trim().is_empty() && !matches!(method, "system.listMethods" | "system.listNotifications") {
        full_params.push(json!(format!("token:{}", rpc_secret.trim())));
    }
    full_params.extend(params);

    let resp = client
        .post(rpc_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": full_params,
        }))
        .send()
        .await
        .map_err(|e| format!("Aria2 RPC ({method}) failed: {e}"))?;
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Aria2 RPC ({method}) JSON: {e}"))?;
    if let Some(err) = val.get("error") {
        return Err(format!("Aria2 RPC ({method}) error: {err}"));
    }
    Ok(val)
}

fn inject_token_into_params(params: &mut Vec<Value>, token: Option<&str>) {
    while params
        .first()
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.starts_with("token:"))
    {
        params.remove(0);
    }
    if let Some(tok) = token {
        params.insert(0, Value::String(format!("token:{tok}")));
    }
}

fn is_blocked_rpc_option_key(key: &str) -> bool {
    let low = key.trim().to_ascii_lowercase();
    BLOCKED_RPC_OPTION_PREFIXES
        .iter()
        .any(|prefix| low == *prefix || low.starts_with(prefix))
}

fn check_rpc_params_safe(method: &str, params: &[Value]) -> Result<(), String> {
    let check_opts = |val: &Value| -> Result<(), String> {
        if let Some(map) = val.as_object() {
            for k in map.keys() {
                if is_blocked_rpc_option_key(k) {
                    return Err(format!("Option '{k}' is blocked over JSON-RPC for security"));
                }
            }
        }
        Ok(())
    };
    match method {
        "aria2.changeGlobalOption" => {
            if let Some(opts) = params.iter().find(|v| v.is_object()) {
                check_opts(opts)?;
            }
        }
        "aria2.changeOption" | "aria2.addUri" | "aria2.addTorrent" | "aria2.addMetalink" => {
            for p in params {
                if p.is_object() {
                    check_opts(p)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn inject_token_into_rpc_call(obj: &mut Value, token: Option<&str>) -> Result<(), String> {
    let Some(map) = obj.as_object_mut() else {
        return Ok(());
    };
    let method = map
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if method == "system.multicall" {
        if let Some(Value::Array(outer)) = map.get_mut("params") {
            if let Some(Value::Array(calls)) = outer.first_mut() {
                for call in calls.iter_mut() {
                    if let Some(sub_map) = call.as_object_mut() {
                        let sub_method = sub_map
                            .get("methodName")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if sub_method.starts_with("aria2.") || sub_method.starts_with("system.") {
                            let arr = sub_map
                                .entry("params")
                                .or_insert_with(|| Value::Array(Vec::new()));
                            if let Value::Array(vec) = arr {
                                check_rpc_params_safe(&sub_method, vec)?;
                                if !matches!(
                                    sub_method.as_str(),
                                    "system.listMethods" | "system.listNotifications"
                                ) {
                                    inject_token_into_params(vec, token);
                                }
                            }
                        }
                    }
                }
            }
        }
        return Ok(());
    }
    if method.starts_with("aria2.") || method.starts_with("system.") {
        let params_entry = map
            .entry("params")
            .or_insert_with(|| Value::Array(Vec::new()));
        if !params_entry.is_array() {
            *params_entry = Value::Array(Vec::new());
        }
        if let Value::Array(vec) = params_entry {
            check_rpc_params_safe(&method, vec)?;
            if !matches!(
                method.as_str(),
                "system.listMethods" | "system.listNotifications"
            ) {
                inject_token_into_params(vec, token);
            }
        }
    }
    Ok(())
}

pub(crate) async fn forward_jsonrpc_raw(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    mut payload: Value,
) -> Result<Value, String> {
    let tok = (!rpc_secret.trim().is_empty()).then_some(rpc_secret.trim());
    match &mut payload {
        Value::Object(_) => inject_token_into_rpc_call(&mut payload, tok)?,
        Value::Array(items) => {
            for item in items.iter_mut() {
                inject_token_into_rpc_call(item, tok)?;
            }
        }
        _ => return Err("JSON-RPC payload must be an object or array".to_string()),
    }
    let resp = client
        .post(rpc_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("Aria2 daemon unreachable: {e}"))?;
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Aria2 response JSON: {e}"))?;
    Ok(val)
}

pub fn relative_to_download_dir(download_dir: &Path, full_path: &str) -> Option<String> {
    let raw = full_path.trim();
    if raw.is_empty() || raw.starts_with("[METADATA]") {
        return None;
    }
    let norm_full = raw.replace('\\', "/");
    let norm_root = download_dir
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    if !norm_root.is_empty() {
        let prefix = format!("{norm_root}/");
        if let Some(rel) = norm_full.strip_prefix(&prefix) {
            let clean = rel.trim_start_matches('/');
            if !clean.is_empty() && !clean.contains("..") {
                return Some(clean.to_string());
            }
        }
    }
    // Canonicalized fallback (handles symlinks in download_dir)
    if let Ok(canon_root) = std::fs::canonicalize(download_dir) {
        if let Ok(canon_full) = std::fs::canonicalize(raw) {
            if let Ok(rel) = canon_full.strip_prefix(&canon_root) {
                let s = rel.to_string_lossy().replace('\\', "/");
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn common_rel_folder(download_dir: &Path, files: &[Value]) -> Option<String> {
    let mut first_root: Option<String> = None;
    for f in files {
        let path_str = f["path"].as_str()?;
        let rel = relative_to_download_dir(download_dir, path_str)?;
        let top = rel.split('/').next()?.to_string();
        if top.is_empty() {
            return None;
        }
        if let Some(ref existing) = first_root {
            if existing != &top {
                return None;
            }
        } else {
            first_root = Some(top);
        }
    }
    first_root
}

fn task_is_metadata(t: &Value) -> bool {
    if t.get("followedBy")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
    {
        if t.get("infoHash").and_then(|v| v.as_str()).is_some() {
            return true;
        }
        if let Some(files) = t.get("files").and_then(|v| v.as_array()) {
            if files.iter().any(|f| {
                let p = f["path"].as_str().unwrap_or("");
                p.starts_with("[METADATA]") || p.to_ascii_lowercase().ends_with(".torrent")
            }) {
                return true;
            }
        }
    }
    if let Some(files) = t.get("files").and_then(|v| v.as_array()) {
        if !files.is_empty()
            && files
                .iter()
                .all(|f| f["path"].as_str().unwrap_or("").starts_with("[METADATA]"))
        {
            return true;
        }
    }
    false
}

fn task_is_torrent(t: &Value) -> bool {
    t.get("infoHash")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
        || t.get("bittorrent")
            .and_then(|v| v.as_object())
            .is_some()
        || t.get("files")
            .and_then(|v| v.as_array())
            .is_some_and(|files| {
                files.iter().any(|f| {
                    f["uris"]
                        .as_array()
                        .is_some_and(|uris| uris.iter().any(|u| {
                            u["uri"]
                                .as_str()
                                .is_some_and(|s| is_magnet_uri(s) || is_torrent_url(s))
                        }))
                })
            })
}

fn task_display_name(t: &Value) -> String {
    if let Some(name) = t["bittorrent"]["info"]["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    if let Some(files) = t["files"].as_array() {
        if let Some(f0) = files.first() {
            if let Some(p) = f0["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(rest) = p.strip_prefix("[METADATA]") {
                    return format!("Metadata: {}", rest.trim());
                }
                if let Some(leaf) = p.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()) {
                    return leaf.to_string();
                }
            }
            if let Some(uri) = f0["uris"][0]["uri"].as_str() {
                if is_magnet_uri(uri) {
                    return magnet_display_name(uri)
                        .unwrap_or_else(|| "Magnet Torrent".to_string());
                }
                if let Some(leaf) = uri
                    .split(['?', '#'])
                    .next()
                    .and_then(|s| s.rsplit('/').next())
                    .filter(|s| !s.is_empty())
                {
                    return leaf.to_string();
                }
            }
        }
    }
    t["gid"].as_str().unwrap_or("Aria2 Task").to_string()
}

fn enrich_task_value(download_dir: &Path, mut task: Value) -> Value {
    let is_meta = task_is_metadata(&task);
    let is_tor = task_is_torrent(&task);
    let is_seeding = task["status"].as_str() == Some("active")
        && task["seeder"].as_str() == Some("true");
    let files_arr = task["files"].as_array().cloned().unwrap_or_default();
    let is_multi = files_arr.len() > 1;
    let display = task_display_name(&task);
    let err_code = task["errorCode"].as_str().unwrap_or("");
    let err_msg = task["errorMessage"].as_str().unwrap_or("");
    let err_hint = if !err_code.is_empty() && err_code != "0" {
        aria2_error_hint(err_code, err_msg)
    } else if !err_msg.is_empty() {
        aria2_error_hint("", err_msg)
    } else {
        String::new()
    };

    let rel_path = if is_meta {
        None
    } else if is_multi {
        common_rel_folder(download_dir, &files_arr).or_else(|| {
            task["bittorrent"]["info"]["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
                .map(ToString::to_string)
        })
    } else {
        files_arr
            .first()
            .and_then(|f| f["path"].as_str())
            .and_then(|p| relative_to_download_dir(download_dir, p))
    };

    let rel_is_dir = rel_path.as_deref().is_some_and(|r| {
        if is_multi {
            return true;
        }
        download_dir.join(r).is_dir()
    });

    if let Some(obj) = task.as_object_mut() {
        obj.insert("display_name".to_string(), json!(display));
        obj.insert("is_torrent".to_string(), json!(is_tor));
        obj.insert("is_metadata".to_string(), json!(is_meta));
        obj.insert("is_multi_file".to_string(), json!(is_multi));
        obj.insert("is_seeding".to_string(), json!(is_seeding));
        obj.insert("file_count".to_string(), json!(files_arr.len()));
        obj.insert("rel_path".to_string(), json!(rel_path));
        obj.insert("rel_is_dir".to_string(), json!(rel_is_dir));
        obj.insert(
            "error_hint".to_string(),
            if err_hint.is_empty() {
                Value::Null
            } else {
                json!(err_hint)
            },
        );
    }
    task
}

fn filter_safe_options(raw: &Value, allowlist: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(map) = raw.as_object() {
        for (k, v) in map {
            let kl = k.trim().to_ascii_lowercase();
            if is_blocked_rpc_option_key(&kl) {
                continue;
            }
            if allowlist.contains(&kl.as_str()) {
                match v {
                    Value::String(s) => {
                        if !s.contains('\r') && !s.contains('\n') && !s.contains('\0') {
                            out.insert(kl, json!(s.trim()));
                        }
                    }
                    Value::Bool(b) => {
                        out.insert(kl, json!(if *b { "true" } else { "false" }));
                    }
                    Value::Number(n) => {
                        out.insert(kl, json!(n.to_string()));
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

pub(crate) async fn aria2_snapshot(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    download_dir: &Path,
) -> Value {
    let keys = json!(ARIA2_TASK_KEYS);
    let batch = json!([
        {"jsonrpc": "2.0", "id": "ver", "method": "aria2.getVersion", "params": []},
        {"jsonrpc": "2.0", "id": "stat", "method": "aria2.getGlobalStat", "params": []},
        {"jsonrpc": "2.0", "id": "act", "method": "aria2.tellActive", "params": [keys.clone()]},
        {"jsonrpc": "2.0", "id": "wait", "method": "aria2.tellWaiting", "params": [0, 200, keys.clone()]},
        {"jsonrpc": "2.0", "id": "stop", "method": "aria2.tellStopped", "params": [0, 200, keys]},
        {"jsonrpc": "2.0", "id": "opts", "method": "aria2.getGlobalOption", "params": []}
    ]);
    match forward_jsonrpc_raw(client, rpc_url, rpc_secret, batch).await {
        Ok(Value::Array(arr)) if arr.len() >= 6 => {
            if let Some(err) = arr[0].get("error") {
                return json!({"available": false, "error": err.to_string()});
            }
            let map_tasks = |v: &Value| -> Vec<Value> {
                v.as_array()
                    .map(|items| {
                        items
                            .iter()
                            .cloned()
                            .map(|t| enrich_task_value(download_dir, t))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let global_opts = filter_safe_options(&arr[5]["result"], SAFE_GLOBAL_OPTIONS);
            json!({
                "available": true,
                "version": arr[0]["result"],
                "global": arr[1]["result"],
                "options": global_opts,
                "download_dir": download_dir.to_string_lossy(),
                "active": map_tasks(&arr[2]["result"]),
                "waiting": map_tasks(&arr[3]["result"]),
                "stopped": map_tasks(&arr[4]["result"])
            })
        }
        Ok(other) => {
            json!({"available": false, "error": format!("Unexpected Aria2 reply: {other}")})
        }
        Err(e) => json!({"available": false, "error": e}),
    }
}

fn apply_task_options(opts: &mut Map<String, Value>, extra: Option<&Aria2TaskOptions>) {
    let Some(ex) = extra else { return };
    if let Some(st) = ex.seed_time {
        if st.is_finite() && st >= 0.0 {
            opts.insert("seed-time".to_string(), json!(format!("{st}")));
        }
    }
    if let Some(sr) = ex.seed_ratio {
        if sr.is_finite() && sr >= 0.0 {
            opts.insert("seed-ratio".to_string(), json!(format!("{sr}")));
        }
    }
    if let Some(ref sf) = ex.select_file {
        let cleaned: String = sf
            .chars()
            .filter(|c| c.is_ascii_digit() || matches!(c, ',' | '-'))
            .collect();
        if !cleaned.is_empty() {
            opts.insert("select-file".to_string(), json!(cleaned));
        }
    }
    if ex.sequential == Some(true) {
        opts.insert("bt-prioritize-piece".to_string(), json!("head=5M,tail=5M"));
    }
    if let Some(p) = ex.pause {
        opts.insert("pause".to_string(), json!(if p { "true" } else { "false" }));
    }
    if let Some(pm) = ex.pause_metadata {
        opts.insert(
            "pause-metadata".to_string(),
            json!(if pm { "true" } else { "false" }),
        );
    }
    if let Some(ref dl) = ex.max_download_limit {
        let clean = dl.trim();
        if !clean.is_empty()
            && clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.')
        {
            opts.insert("max-download-limit".to_string(), json!(clean));
        }
    }
    if let Some(ref ul) = ex.max_upload_limit {
        let clean = ul.trim();
        if !clean.is_empty()
            && clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.')
        {
            opts.insert("max-upload-limit".to_string(), json!(clean));
        }
    }
    if let Some(mp) = ex.bt_max_peers {
        opts.insert("bt-max-peers".to_string(), json!(mp.clamp(0, 200).to_string()));
    }
    if let Some(sm) = ex.bt_save_metadata {
        opts.insert(
            "bt-save-metadata".to_string(),
            json!(if sm { "true" } else { "false" }),
        );
    }
}

fn header_map_to_aria_vec(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in headers.iter() {
        if let Ok(val) = v.to_str() {
            out.push(format!("{}: {}", k.as_str(), val));
        }
    }
    out
}

pub(crate) async fn aria2_add_uris(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    target_dir: &Path,
    raw_urls: Vec<String>,
    desired_name: Option<String>,
    conns: usize,
    raw_headers: Option<HashMap<String, String>>,
    extra_opts: Option<&Aria2TaskOptions>,
) -> Result<String, String> {
    let safe_headers = sanitize_headers(&raw_headers);
    let aria_headers = header_map_to_aria_vec(&safe_headers);
    let mut has_magnet_or_torrent = false;
    let mut validated_urls = Vec::new();
    let mut inferred_ext: Option<String> = None;
    let mut cd_fallback_name: Option<String> = None;

    for raw in raw_urls {
        let u = raw.trim();
        if u.is_empty() || u.contains('\r') || u.contains('\n') {
            continue;
        }
        if is_magnet_uri(u) {
            has_magnet_or_torrent = true;
            validated_urls.push(u.to_string());
        } else {
            let parsed = validate_public_url(u).await?;
            if is_torrent_url(parsed.as_str()) || is_metalink_url(parsed.as_str()) {
                has_magnet_or_torrent = true;
                validated_urls.push(parsed.to_string());
            } else {
                // Pre-resolve cross-subdomain redirects (e.g. www.pexels.com -> videos.pexels.com)
                // using DNS-pinned fresh connections so aria2 never reuses a mismatched TLS socket.
                match resolve_redirect_url(parsed.as_str(), &safe_headers, 12).await {
                    Ok(resolved) => {
                        if is_torrent_url(resolved.final_url.as_str())
                            || is_metalink_url(resolved.final_url.as_str())
                            || resolved
                                .content_type
                                .as_deref()
                                .is_some_and(|ct| ct.to_ascii_lowercase().contains("bittorrent"))
                        {
                            has_magnet_or_torrent = true;
                        }
                        if inferred_ext.is_none() {
                            inferred_ext = infer_filename_extension(
                                &resolved.final_url,
                                resolved.cd_filename.as_deref(),
                                resolved.content_type.as_deref(),
                            );
                        }
                        if cd_fallback_name.is_none() {
                            cd_fallback_name = resolved.cd_filename;
                        }
                        validated_urls.push(resolved.final_url.to_string());
                    }
                    Err(_) => {
                        if inferred_ext.is_none() {
                            inferred_ext = infer_filename_extension(&parsed, None, None);
                        }
                        validated_urls.push(parsed.to_string());
                    }
                }
            }
        }
    }
    if validated_urls.is_empty() {
        return Err("Provide at least one valid http(s) or magnet URI".to_string());
    }

    let split_str = conns.clamp(1, 32).to_string();
    let max_per_srv_str = conns.clamp(1, 16).to_string();
    let keep_alive = extra_opts
        .and_then(|o| o.enable_http_keep_alive)
        .unwrap_or(false);
    let mut opts = Map::new();
    opts.insert("dir".to_string(), json!(target_dir.to_string_lossy()));
    opts.insert("split".to_string(), json!(split_str));
    opts.insert("max-connection-per-server".to_string(), json!(max_per_srv_str));
    opts.insert("min-split-size".to_string(), json!("1M"));
    opts.insert("continue".to_string(), json!("true"));
    opts.insert(
        "enable-http-keep-alive".to_string(),
        json!(if keep_alive { "true" } else { "false" }),
    );
    if !has_magnet_or_torrent && !aria_headers.is_empty() {
        opts.insert("header".to_string(), json!(aria_headers));
    } else if has_magnet_or_torrent && !validated_urls.iter().all(|u| is_magnet_uri(u)) && !aria_headers.is_empty() {
        // Fetching a remote .torrent/.metalink URL may need Referer/User-Agent headers.
        opts.insert("header".to_string(), json!(aria_headers));
    }
    if !has_magnet_or_torrent {
        let base_name = desired_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(cd_fallback_name.as_deref());
        if let Some(name) = base_name {
            let mut clean = sanitize_filename(name, "");
            if let Some(ref ext) = inferred_ext {
                clean = ensure_filename_extension(&clean, ext);
            }
            if !clean.is_empty() {
                opts.insert("out".to_string(), json!(unique_filename(target_dir, &clean)));
            }
        }
    }
    apply_task_options(&mut opts, extra_opts);

    let val = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "ui_add",
        "aria2.addUri",
        vec![json!(validated_urls), Value::Object(opts)],
    )
    .await?;
    val["result"]
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| "Aria2 did not return task GID".to_string())
}

pub(crate) async fn aria2_add_encoded_file(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    target_dir: &Path,
    kind: &str,
    raw_bytes: &[u8],
    extra_opts: Option<&Aria2TaskOptions>,
) -> Result<String, String> {
    if raw_bytes.is_empty() {
        return Err("Uploaded torrent/metalink file is empty".to_string());
    }
    if raw_bytes.len() > MAX_TORRENT_UPLOAD_BYTES {
        return Err(format!(
            "File exceeds maximum allowed size ({} MB)",
            MAX_TORRENT_UPLOAD_BYTES / (1024 * 1024)
        ));
    }
    let encoded = B64STD.encode(raw_bytes);
    let mut opts = Map::new();
    opts.insert("dir".to_string(), json!(target_dir.to_string_lossy()));
    opts.insert("continue".to_string(), json!("true"));
    opts.insert("enable-http-keep-alive".to_string(), json!("false"));
    apply_task_options(&mut opts, extra_opts);

    let (method, params) = if kind.eq_ignore_ascii_case("metalink") {
        (
            "aria2.addMetalink",
            vec![json!(encoded), Value::Object(opts)],
        )
    } else {
        (
            "aria2.addTorrent",
            vec![json!(encoded), json!([]), Value::Object(opts)],
        )
    };
    let val = aria2_rpc(client, rpc_url, rpc_secret, "ui_add_file", method, params).await?;
    if let Some(gid) = val["result"].as_str() {
        return Ok(gid.to_string());
    }
    if let Some(arr) = val["result"].as_array() {
        if let Some(gid) = arr.first().and_then(|v| v.as_str()) {
            return Ok(gid.to_string());
        }
    }
    Err("Aria2 did not return task GID".to_string())
}

pub(crate) async fn aria2_get_files(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    download_dir: &Path,
    gid: &str,
) -> Result<Value, String> {
    let val = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "files",
        "aria2.getFiles",
        vec![json!(gid)],
    )
    .await?;
    let mut out = Vec::new();
    if let Some(arr) = val["result"].as_array() {
        for f in arr {
            let mut item = f.clone();
            let path_str = f["path"].as_str().unwrap_or("");
            let rel = relative_to_download_dir(download_dir, path_str);
            let total = f["length"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let done = f["completedLength"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let lower = path_str.to_ascii_lowercase();
            let is_media = [".mp4", ".m4v", ".mkv", ".webm", ".mov", ".avi", ".ts", ".mp3", ".m4a", ".flac", ".wav", ".ogg"]
                .iter()
                .any(|ext| lower.ends_with(ext));
            let is_complete = total > 0 && done >= total && rel.is_some();
            if let Some(obj) = item.as_object_mut() {
                obj.insert("rel_path".to_string(), json!(rel));
                obj.insert("is_media".to_string(), json!(is_media));
                obj.insert("is_complete".to_string(), json!(is_complete));
            }
            out.push(item);
        }
    }
    Ok(json!({ "ok": true, "gid": gid, "files": out }))
}

pub(crate) async fn aria2_get_peers(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    gid: &str,
) -> Result<Value, String> {
    let val = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "peers",
        "aria2.getPeers",
        vec![json!(gid)],
    )
    .await?;
    Ok(json!({ "ok": true, "gid": gid, "peers": val["result"] }))
}

pub(crate) async fn aria2_get_task_options(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    gid: &str,
) -> Result<Value, String> {
    let val = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "task_opts",
        "aria2.getOption",
        vec![json!(gid)],
    )
    .await?;
    let filtered = filter_safe_options(&val["result"], MUTABLE_TASK_OPTIONS);
    Ok(json!({ "ok": true, "gid": gid, "options": filtered }))
}

pub(crate) async fn aria2_set_task_options(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    gid: &str,
    raw_opts: &Value,
) -> Result<Value, String> {
    let safe = filter_safe_options(raw_opts, MUTABLE_TASK_OPTIONS);
    if safe.is_empty() {
        return Err("No valid mutable task options supplied".to_string());
    }
    // Note: aria2 requires select-file changes on active tasks to be paused briefly?
    // Actually aria2 1.37 supports select-file only while paused/waiting; pause->apply->resume safely if needed.
    let needs_pause = safe.contains_key("select-file");
    let mut was_active = false;
    if needs_pause {
        if let Ok(st) = aria2_rpc(
            client,
            rpc_url,
            rpc_secret,
            "st_opt",
            "aria2.tellStatus",
            vec![json!(gid), json!(["status"])],
        )
        .await
        {
            if st["result"]["status"].as_str() == Some("active") {
                was_active = true;
                let _ = aria2_rpc(
                    client,
                    rpc_url,
                    rpc_secret,
                    "opt_pause",
                    "aria2.forcePause",
                    vec![json!(gid)],
                )
                .await;
                for _ in 0..10 {
                    if let Ok(s2) = aria2_rpc(
                        client,
                        rpc_url,
                        rpc_secret,
                        "st_opt2",
                        "aria2.tellStatus",
                        vec![json!(gid), json!(["status"])],
                    )
                    .await
                    {
                        if s2["result"]["status"].as_str() != Some("active") {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        }
    }
    let res = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "set_task_opts",
        "aria2.changeOption",
        vec![json!(gid), Value::Object(safe.clone())],
    )
    .await;
    if was_active {
        let _ = aria2_rpc(
            client,
            rpc_url,
            rpc_secret,
            "opt_unpause",
            "aria2.unpause",
            vec![json!(gid)],
        )
        .await;
    }
    res?;
    Ok(json!({ "ok": true, "gid": gid, "applied": safe }))
}

pub(crate) async fn aria2_get_global_options(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
) -> Result<Value, String> {
    let val = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "gopts",
        "aria2.getGlobalOption",
        vec![],
    )
    .await?;
    let filtered = filter_safe_options(&val["result"], SAFE_GLOBAL_OPTIONS);
    Ok(json!({ "ok": true, "options": filtered }))
}

pub(crate) async fn aria2_set_global_options(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    raw_opts: &Value,
) -> Result<Value, String> {
    let safe = filter_safe_options(raw_opts, MUTABLE_GLOBAL_OPTIONS);
    if safe.is_empty() {
        return Err("No valid mutable global options supplied".to_string());
    }
    aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "set_gopts",
        "aria2.changeGlobalOption",
        vec![Value::Object(safe.clone())],
    )
    .await?;
    Ok(json!({ "ok": true, "applied": safe }))
}

async fn delete_task_artifacts(
    download_dir: &Path,
    task: &Value,
) -> bool {
    let mut deleted_any = false;
    let files_arr = task["files"].as_array().cloned().unwrap_or_default();
    let is_multi = files_arr.len() > 1;
    let candidates: Vec<String> = if is_multi {
        if let Some(folder) = common_rel_folder(download_dir, &files_arr) {
            vec![folder]
        } else {
            files_arr
                .iter()
                .filter_map(|f| f["path"].as_str())
                .filter_map(|p| relative_to_download_dir(download_dir, p))
                .collect()
        }
    } else {
        files_arr
            .first()
            .and_then(|f| f["path"].as_str())
            .and_then(|p| relative_to_download_dir(download_dir, p))
            .into_iter()
            .collect()
    };

    for rel in candidates {
        if let Ok((abs, clean)) = resolve_safe_rel_path(download_dir, &rel, false) {
            if clean.is_empty() {
                continue;
            }
            if let Ok(meta) = tokio::fs::metadata(&abs).await {
                if meta.is_dir() {
                    if tokio::fs::remove_dir_all(&abs).await.is_ok() {
                        deleted_any = true;
                    }
                } else if tokio::fs::remove_file(&abs).await.is_ok() {
                    deleted_any = true;
                }
            }
            let sidecar = abs.with_file_name(format!(
                "{}.aria2",
                abs.file_name().and_then(|n| n.to_str()).unwrap_or("")
            ));
            let _ = tokio::fs::remove_file(sidecar).await;
        }
    }
    deleted_any
}

pub(crate) async fn aria2_control(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    download_dir: &Path,
    action: &str,
    gid: Option<&str>,
) -> Result<Value, String> {
    let need_gid = || {
        gid.map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing task GID".to_string())
    };
    match action {
        "pause" => {
            aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "act",
                "aria2.forcePause",
                vec![json!(need_gid()?)],
            )
            .await
        }
        "resume" => {
            aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "act",
                "aria2.unpause",
                vec![json!(need_gid()?)],
            )
            .await
        }
        "remove" => {
            let g = need_gid()?;
            let _ = aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "rm1",
                "aria2.forceRemove",
                vec![json!(g)],
            )
            .await;
            match aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "rm2",
                "aria2.removeDownloadResult",
                vec![json!(g)],
            )
            .await
            {
                Ok(v) => Ok(v),
                Err(_) => Ok(json!({"result": "OK"})),
            }
        }
        "delete_files" => {
            let g = need_gid()?;
            let task_info = aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "df_st",
                "aria2.tellStatus",
                vec![json!(g), json!(["files", "bittorrent", "dir"])],
            )
            .await
            .ok()
            .map(|v| v["result"].clone());
            let _ = aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "df_rm1",
                "aria2.forceRemove",
                vec![json!(g)],
            )
            .await;
            let _ = aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "df_rm2",
                "aria2.removeDownloadResult",
                vec![json!(g)],
            )
            .await;
            let deleted_files = if let Some(info) = task_info {
                delete_task_artifacts(download_dir, &info).await
            } else {
                false
            };
            Ok(json!({"result": "OK", "deleted_files": deleted_files}))
        }
        "retry" => {
            let g = need_gid()?;
            let info = aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "rt_st",
                "aria2.tellStatus",
                vec![json!(g), json!(["dir", "files", "bittorrent"])],
            )
            .await?;
            let mut uris: Vec<String> = Vec::new();
            if let Some(files) = info["result"]["files"].as_array() {
                if let Some(u_arr) = files.first().and_then(|f| f["uris"].as_array()) {
                    for u in u_arr {
                        if let Some(s) = u["uri"].as_str().map(str::trim).filter(|s| !s.is_empty())
                        {
                            if !uris.contains(&s.to_string()) {
                                uris.push(s.to_string());
                            }
                        }
                    }
                }
            }
            if uris.is_empty() {
                return Err("This task has no recoverable URI to retry (re-upload .torrent if needed)".to_string());
            }
            let dir_str = info["result"]["dir"].as_str().unwrap_or("");
            let target_dir = if let Some(rel) = relative_to_download_dir(download_dir, dir_str) {
                resolve_safe_rel_path(download_dir, &rel, false)
                    .map(|(p, _)| p)
                    .unwrap_or_else(|_| download_dir.to_path_buf())
            } else {
                download_dir.to_path_buf()
            };
            let _ = tokio::fs::create_dir_all(&target_dir).await;
            let new_gid = aria2_add_uris(
                client,
                rpc_url,
                rpc_secret,
                &target_dir,
                uris,
                None,
                8,
                None,
                None,
            )
            .await?;
            let _ = aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "rt_rm",
                "aria2.removeDownloadResult",
                vec![json!(g)],
            )
            .await;
            Ok(json!({"result": new_gid}))
        }
        "pause_all" => {
            aria2_rpc(client, rpc_url, rpc_secret, "pall", "aria2.forcePauseAll", vec![]).await
        }
        "resume_all" => {
            aria2_rpc(client, rpc_url, rpc_secret, "uall", "aria2.unpauseAll", vec![]).await
        }
        "purge" => {
            aria2_rpc(
                client,
                rpc_url,
                rpc_secret,
                "prg",
                "aria2.purgeDownloadResult",
                vec![],
            )
            .await
        }
        _ => Err(format!("Unsupported aria2 action '{action}'")),
    }
}

pub async fn purge_existing_aria2_target(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    target_path: &Path,
) {
    let target_str = target_path.to_string_lossy();
    let mut matching_gids: Vec<String> = Vec::new();
    let keys = json!(["gid", "files"]);

    if let Ok(v) = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "active",
        "aria2.tellActive",
        vec![keys.clone()],
    )
    .await
    {
        collect_matching_gids(&v["result"], &target_str, &mut matching_gids);
    }
    if let Ok(v) = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "waiting",
        "aria2.tellWaiting",
        vec![json!(0), json!(200), keys.clone()],
    )
    .await
    {
        collect_matching_gids(&v["result"], &target_str, &mut matching_gids);
    }
    if let Ok(v) = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        "stopped_or_paused",
        "aria2.tellStopped",
        vec![json!(0), json!(200), keys],
    )
    .await
    {
        collect_matching_gids(&v["result"], &target_str, &mut matching_gids);
    }

    for stale_gid in matching_gids {
        let _ = aria2_rpc(
            client,
            rpc_url,
            rpc_secret,
            "purge_rm",
            "aria2.forceRemove",
            vec![json!(stale_gid)],
        )
        .await;
        let _ = aria2_rpc(
            client,
            rpc_url,
            rpc_secret,
            "purge_res",
            "aria2.removeDownloadResult",
            vec![json!(stale_gid)],
        )
        .await;
    }
}

fn collect_matching_gids(list: &Value, target_str: &str, out: &mut Vec<String>) {
    if let Some(arr) = list.as_array() {
        for item in arr {
            let gid = match item["gid"].as_str() {
                Some(g) => g,
                None => continue,
            };
            if let Some(files) = item["files"].as_array() {
                if files
                    .iter()
                    .any(|f| f["path"].as_str() == Some(target_str))
                {
                    if !out.iter().any(|existing| existing == gid) {
                        out.push(gid.to_string());
                    }
                }
            }
        }
    }
}

async fn aria2_add_uri(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    job_id: &str,
    url: &str,
    download_dir: &Path,
    out_name: Option<&str>,
    conns: usize,
    start_paused: bool,
    aria_headers: &[String],
    is_torrent_like: bool,
) -> Result<String, String> {
    let split_s = conns.clamp(1, 32).to_string();
    let max_per_srv_s = conns.clamp(1, 16).to_string();
    let mut opts = Map::new();
    opts.insert("dir".to_string(), json!(download_dir.to_string_lossy()));
    opts.insert("split".to_string(), json!(split_s));
    opts.insert("max-connection-per-server".to_string(), json!(max_per_srv_s));
    opts.insert("min-split-size".to_string(), json!("1M"));
    opts.insert("continue".to_string(), json!("true"));
    opts.insert("enable-http-keep-alive".to_string(), json!("false"));
    opts.insert(
        "pause".to_string(),
        json!(if start_paused { "true" } else { "false" }),
    );
    if is_torrent_like {
        opts.insert("seed-time".to_string(), json!("0"));
        opts.insert("bt-save-metadata".to_string(), json!("true"));
    }
    if let Some(name) = out_name.filter(|s| !s.is_empty()) {
        opts.insert("out".to_string(), json!(name));
    }
    if !aria_headers.is_empty() && !is_magnet_uri(url) {
        opts.insert("header".to_string(), json!(aria_headers));
    }
    let val = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        job_id,
        "aria2.addUri",
        vec![json!([url]), Value::Object(opts)],
    )
    .await?;
    val["result"]
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| "Aria2 did not return GID".to_string())
}

fn strip_referrer_headers(headers: &HeaderMap) -> HeaderMap {
    let mut h = headers.clone();
    h.remove(REFERER);
    h.remove(ORIGIN);
    h
}

pub async fn run_aria2_download(
    client: Client,
    rpc_url: String,
    rpc_secret: String,
    download_dir: PathBuf,
    job_id: String,
    raw_url: String,
    desired_name: Option<String>,
    resume_target: Option<String>,
    desired_connections: Arc<AtomicUsize>,
    rescale_notify: Arc<Notify>,
    raw_headers: Option<HashMap<String, String>>,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    on_update: impl Fn(Box<dyn FnOnce(&mut DownloadJob) + Send>) + Send + Sync + Clone + 'static,
) -> Result<DownloadOutcome, String> {
    let is_magnet = is_magnet_uri(raw_url.trim());
    let mut safe_headers = sanitize_headers(&raw_headers);
    let mut is_torrent_like = is_magnet || is_torrent_url(&raw_url) || is_metalink_url(&raw_url);
    let mut effective_url: String;
    let mut inferred_ext: Option<String> = None;
    let mut cd_fallback_name: Option<String> = None;

    if is_magnet {
        effective_url = raw_url.trim().to_string();
    } else {
        let validated = validate_public_url(&raw_url).await?;
        effective_url = validated.to_string();
        if !is_torrent_like {
            // Cleaner app-level fix: resolve cross-subdomain redirects with DNS-pinned fresh TLS
            // connections so aria2c never reuses a mismatched SNI socket (e.g. www. -> videos.).
            match resolve_redirect_url(validated.as_str(), &safe_headers, 12).await {
                Ok(resolved) => {
                    if is_torrent_url(resolved.final_url.as_str())
                        || is_metalink_url(resolved.final_url.as_str())
                        || resolved
                            .content_type
                            .as_deref()
                            .is_some_and(|ct| ct.to_ascii_lowercase().contains("bittorrent"))
                    {
                        is_torrent_like = true;
                    }
                    inferred_ext = infer_filename_extension(
                        &resolved.final_url,
                        resolved.cd_filename.as_deref(),
                        resolved.content_type.as_deref(),
                    );
                    cd_fallback_name = resolved.cd_filename;
                    effective_url = resolved.final_url.to_string();
                }
                Err(_) => {
                    inferred_ext = infer_filename_extension(&validated, None, None);
                }
            }
        }
    }

    let out_name_opt: Option<String> = if is_torrent_like {
        None
    } else {
        let fallback_name = cd_fallback_name
            .as_deref()
            .or_else(|| {
                reqwest::Url::parse(&effective_url)
                    .ok()
                    .and_then(|u| {
                        u.path_segments()
                            .and_then(|mut s| s.next_back())
                            .map(ToString::to_string)
                    })
                    .filter(|s| !s.is_empty())
                    .as_deref()
                    .map(|_| "download")
            })
            .unwrap_or("download");
        let computed = match resume_target.as_deref() {
            Some(prev)
                if !prev.is_empty()
                    && !prev.contains('/')
                    && !prev.contains('\\')
                    && !prev.contains("..")
                    && download_dir.join(format!("{prev}.aria2")).exists() =>
            {
                prev.to_string()
            }
            _ => {
                let raw_leaf = desired_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or(cd_fallback_name.as_deref())
                    .or_else(|| {
                        let parsed = url::Url::parse(&effective_url).ok()?;
                        parsed
                            .path_segments()
                            .and_then(|mut s| s.next_back())
                            .filter(|s| !s.is_empty())
                            .map(|_| fallback_name)
                    })
                    .unwrap_or(fallback_name);
                let mut clean = if desired_name
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                    || cd_fallback_name.is_some()
                {
                    sanitize_filename(raw_leaf, "")
                } else {
                    let parsed_leaf = url::Url::parse(&effective_url)
                        .ok()
                        .and_then(|u| {
                            u.path_segments()
                                .and_then(|mut s| s.next_back())
                                .map(ToString::to_string)
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "download".to_string());
                    sanitize_filename(&parsed_leaf, "")
                };
                if let Some(ref ext) = inferred_ext {
                    clean = ensure_filename_extension(&clean, ext);
                }
                unique_filename(&download_dir, &clean)
            }
        };
        let target_full_path = download_dir.join(&computed);
        purge_existing_aria2_target(&client, &rpc_url, &rpc_secret, &target_full_path).await;
        Some(computed)
    };

    let mut aria_headers = header_map_to_aria_vec(&safe_headers);
    let mut retried_without_ref = false;

    let mut active_conns = desired_connections.load(Ordering::Relaxed).clamp(1, 32);
    let initial_pause = pause_flag.load(Ordering::Relaxed);
    let mut gid = aria2_add_uri(
        &client,
        &rpc_url,
        &rpc_secret,
        &job_id,
        &effective_url,
        &download_dir,
        out_name_opt.as_deref(),
        active_conns,
        initial_pause,
        &aria_headers,
        is_torrent_like,
    )
    .await?;

    let initial_temp_target = out_name_opt.clone();
    let mode_label = if is_torrent_like {
        "aria2 (torrent)".to_string()
    } else {
        format!("aria2 ({active_conns}x)")
    };
    on_update(Box::new(move |job| {
        job.status = if initial_pause {
            JobStatus::Paused
        } else {
            JobStatus::Downloading
        };
        job.connections = active_conns;
        job.resolved_mode = mode_label;
        if let Some(ref t) = initial_temp_target {
            job.temp_target = Some(t.clone());
        }
        job.updated_at = Utc::now().to_rfc3339();
    }));

    let mut was_paused = initial_pause;
    let mut followed_count = 0usize;
    let mut current_out_name = out_name_opt;
    let mut active_torrent_label: Option<String> = if is_magnet {
        magnet_display_name(&effective_url)
    } else {
        None
    };

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            let st_info = aria2_rpc(
                &client,
                &rpc_url,
                &rpc_secret,
                "cancel_st",
                "aria2.tellStatus",
                vec![json!(gid), json!(["files", "bittorrent", "dir"])],
            )
            .await
            .ok()
            .map(|v| v["result"].clone());
            let _ = aria2_rpc(
                &client,
                &rpc_url,
                &rpc_secret,
                "cancel",
                "aria2.forceRemove",
                vec![json!(gid)],
            )
            .await;
            let _ = aria2_rpc(
                &client,
                &rpc_url,
                &rpc_secret,
                "cancel_res",
                "aria2.removeDownloadResult",
                vec![json!(gid)],
            )
            .await;
            if let Some(ref name) = current_out_name {
                let _ = tokio::fs::remove_file(download_dir.join(name)).await;
                let _ = tokio::fs::remove_file(download_dir.join(format!("{name}.aria2"))).await;
            } else if let Some(info) = st_info {
                let _ = delete_task_artifacts(&download_dir, &info).await;
            }
            return Err("Cancelled by user".to_string());
        }

        let want_pause = pause_flag.load(Ordering::Relaxed);
        let target_conns = desired_connections.load(Ordering::SeqCst).clamp(1, 32);
        if target_conns != active_conns {
            if is_torrent_like {
                let bt_peers = (target_conns * 3).clamp(10, 120).to_string();
                let _ = aria2_rpc(
                    &client,
                    &rpc_url,
                    &rpc_secret,
                    "bt_opt",
                    "aria2.changeOption",
                    vec![json!(gid), json!({"bt-max-peers": bt_peers})],
                )
                .await;
                active_conns = target_conns;
            } else if let Some(ref out_name) = current_out_name {
                let _ = aria2_rpc(
                    &client,
                    &rpc_url,
                    &rpc_secret,
                    "rescale_pause",
                    "aria2.forcePause",
                    vec![json!(gid)],
                )
                .await;
                let mut observed_status = String::new();
                for _ in 0..15 {
                    if let Ok(st_val) = aria2_rpc(
                        &client,
                        &rpc_url,
                        &rpc_secret,
                        "st",
                        "aria2.tellStatus",
                        vec![json!(gid), json!(["status"])],
                    )
                    .await
                    {
                        observed_status =
                            st_val["result"]["status"].as_str().unwrap_or("").to_string();
                        if matches!(
                            observed_status.as_str(),
                            "paused" | "complete" | "error" | "removed"
                        ) {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                if observed_status != "complete"
                    && observed_status != "error"
                    && observed_status != "removed"
                {
                    if observed_status == "paused"
                        && download_dir.join(format!("{out_name}.aria2")).exists()
                    {
                        let _ = aria2_rpc(
                            &client,
                            &rpc_url,
                            &rpc_secret,
                            "rescale_rm",
                            "aria2.forceRemove",
                            vec![json!(gid)],
                        )
                        .await;
                        let _ = aria2_rpc(
                            &client,
                            &rpc_url,
                            &rpc_secret,
                            "rescale_rm_res",
                            "aria2.removeDownloadResult",
                            vec![json!(gid)],
                        )
                        .await;
                        gid = aria2_add_uri(
                            &client,
                            &rpc_url,
                            &rpc_secret,
                            &job_id,
                            &effective_url,
                            &download_dir,
                            Some(out_name.as_str()),
                            target_conns,
                            want_pause,
                            &aria_headers,
                            false,
                        )
                        .await?;
                        was_paused = want_pause;
                    } else {
                        let split_s = target_conns.clamp(1, 32).to_string();
                        let max_per_srv_s = target_conns.clamp(1, 16).to_string();
                        let _ = aria2_rpc(
                            &client,
                            &rpc_url,
                            &rpc_secret,
                            "opt",
                            "aria2.changeOption",
                            vec![
                                json!(gid),
                                json!({"split": split_s, "max-connection-per-server": max_per_srv_s}),
                            ],
                        )
                        .await;
                        was_paused = observed_status == "paused";
                    }
                    active_conns = target_conns;
                    on_update(Box::new(move |job| {
                        job.connections = target_conns;
                        job.resolved_mode = format!("aria2 ({target_conns}x)");
                        job.updated_at = Utc::now().to_rfc3339();
                    }));
                }
            }
        }

        let want_pause = pause_flag.load(Ordering::Relaxed);
        if want_pause != was_paused {
            was_paused = want_pause;
            let rpc_method = if want_pause {
                "aria2.forcePause"
            } else {
                "aria2.unpause"
            };
            let _ = aria2_rpc(
                &client,
                &rpc_url,
                &rpc_secret,
                "pause_toggle",
                rpc_method,
                vec![json!(gid)],
            )
            .await;
            on_update(Box::new(move |job| {
                job.status = if want_pause {
                    JobStatus::Paused
                } else {
                    JobStatus::Downloading
                };
                if want_pause {
                    job.speed_bps = 0;
                }
                job.updated_at = Utc::now().to_rfc3339();
            }));
        }

        if want_pause {
            tokio::select! {
                _ = rescale_notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(500)) => {},
            }
            continue;
        }

        let status_json = aria2_rpc(
            &client,
            &rpc_url,
            &rpc_secret,
            "status",
            "aria2.tellStatus",
            vec![json!(gid), json!(ARIA2_TASK_KEYS)],
        )
        .await?;
        let res = &status_json["result"];
        let st = res["status"].as_str().unwrap_or("");
        let is_meta = task_is_metadata(res);
        let is_tor_now = is_torrent_like || task_is_torrent(res);
        if is_tor_now && !is_torrent_like {
            is_torrent_like = true;
            current_out_name = None;
        }

        let total = res["totalLength"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let done = res["completedLength"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let speed = res["downloadSpeed"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let peers = res["connections"]
            .as_str()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let seeders = res["numSeeders"]
            .as_str()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let is_seeding = st == "active" && res["seeder"].as_str() == Some("true");

        let next_bt_name = res["bittorrent"]["info"]["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let Some(ref bn) = next_bt_name {
            active_torrent_label = Some(bn.clone());
        }

        let pct = if is_meta {
            0.0
        } else if total > 0 {
            ((done as f64) / (total as f64)) * 100.0
        } else {
            0.0
        };

        let mode_display = if is_meta {
            "aria2 (metadata)".to_string()
        } else if is_tor_now {
            format!("aria2 (torrent · {peers}P/{seeders}S)")
        } else {
            format!("aria2 ({active_conns}x)")
        };
        let label_for_update = active_torrent_label.clone();
        let temp_target_update = if is_tor_now && !is_meta {
            res["files"]
                .as_array()
                .and_then(|files| {
                    if files.len() > 1 {
                        common_rel_folder(&download_dir, files)
                    } else {
                        files
                            .first()
                            .and_then(|f| f["path"].as_str())
                            .and_then(|p| relative_to_download_dir(&download_dir, p))
                    }
                })
        } else {
            current_out_name.clone()
        };

        on_update(Box::new(move |job| {
            job.bytes_downloaded = done;
            job.total_bytes = if total > 0 { Some(total) } else { None };
            job.speed_bps = speed;
            job.progress_pct = pct.min(100.0);
            job.resolved_mode = mode_display;
            if let Some(lbl) = label_for_update {
                if !lbl.is_empty() && !job.title.starts_with(&lbl) {
                    job.title = lbl.clone();
                    job.filename = lbl;
                }
            }
            if let Some(tt) = temp_target_update {
                job.temp_target = Some(tt);
            }
            job.updated_at = Utc::now().to_rfc3339();
        }));

        // Handle magnet / .torrent metadata completion -> follow actual payload GID!
        if (st == "complete" || is_seeding)
            && followed_count < 4
        {
            if let Some(next_gid) = res["followedBy"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != gid)
            {
                followed_count += 1;
                is_torrent_like = true;
                current_out_name = None;
                gid = next_gid.to_string();
                let _ = aria2_rpc(
                    &client,
                    &rpc_url,
                    &rpc_secret,
                    "seed_zero",
                    "aria2.changeOption",
                    vec![json!(gid), json!({"seed-time": "0"})],
                )
                .await;
                continue;
            }
        }

        if st == "complete" || (is_seeding && total > 0 && done >= total) {
            if is_seeding {
                let _ = aria2_rpc(
                    &client,
                    &rpc_url,
                    &rpc_secret,
                    "stop_seed",
                    "aria2.forceRemove",
                    vec![json!(gid)],
                )
                .await;
            }
            let files_arr = res["files"].as_array().cloned().unwrap_or_default();
            if files_arr.len() > 1 {
                let folder_name = common_rel_folder(&download_dir, &files_arr)
                    .or(next_bt_name)
                    .unwrap_or_else(|| "torrent".to_string());
                let total_size = if total > 0 { total } else { done };
                let file_count = files_arr.len();
                return Ok(DownloadOutcome {
                    file_name: folder_name,
                    file_size: total_size,
                    crc32: None,
                    sha256: None,
                    verified_bytes: Some(total_size),
                    verified_streams: Some(format!("BitTorrent · {file_count} files")),
                });
            }

            let actual_path = files_arr
                .first()
                .and_then(|f| f["path"].as_str())
                .map(PathBuf::from)
                .or_else(|| current_out_name.as_ref().map(|n| download_dir.join(n)))
                .ok_or_else(|| "Aria2 completed without output path".to_string())?;
            let rel_name = relative_to_download_dir(&download_dir, &actual_path.to_string_lossy())
                .unwrap_or_else(|| {
                    actual_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("download")
                        .to_string()
                });
            let meta = tokio::fs::metadata(&actual_path).await;
            if meta.is_ok_and(|m| m.is_dir()) {
                return Ok(DownloadOutcome {
                    file_name: rel_name,
                    file_size: if total > 0 { total } else { done },
                    crc32: None,
                    sha256: None,
                    verified_bytes: Some(if total > 0 { total } else { done }),
                    verified_streams: Some("BitTorrent folder".to_string()),
                });
            }
            let (size, crc32_hex, sha256_hex) = compute_file_hashes(&actual_path).await?;
            if total > 0 && size != total {
                return Err(format!(
                    "Verification failed: expected {total} bytes, got {size} bytes"
                ));
            }
            let stream_summary = probe_media_streams(&actual_path).await.ok().map(|(s, _)| s);
            return Ok(DownloadOutcome {
                file_name: rel_name,
                file_size: size,
                crc32: Some(crc32_hex),
                sha256: Some(sha256_hex),
                verified_bytes: Some(size),
                verified_streams: stream_summary,
            });
        }

        match st {
            "error" => {
                let code = res["errorCode"].as_str().unwrap_or("");
                let msg = res["errorMessage"]
                    .as_str()
                    .unwrap_or("Aria2 download error");
                // If HTTP 403 occurred with Referer/Origin headers, retry once cleanly without them.
                if !is_torrent_like
                    && !retried_without_ref
                    && (code == "22" || msg.contains("status=403"))
                    && (safe_headers.contains_key(REFERER) || safe_headers.contains_key(ORIGIN))
                {
                    retried_without_ref = true;
                    safe_headers = strip_referrer_headers(&safe_headers);
                    aria_headers = header_map_to_aria_vec(&safe_headers);
                    let _ = aria2_rpc(
                        &client,
                        &rpc_url,
                        &rpc_secret,
                        "retry_rm",
                        "aria2.removeDownloadResult",
                        vec![json!(gid)],
                    )
                    .await;
                    gid = aria2_add_uri(
                        &client,
                        &rpc_url,
                        &rpc_secret,
                        &job_id,
                        &effective_url,
                        &download_dir,
                        current_out_name.as_deref(),
                        active_conns,
                        false,
                        &aria_headers,
                        false,
                    )
                    .await?;
                    continue;
                }
                let hint = aria2_error_hint(code, msg);
                if !hint.is_empty() {
                    return Err(format!("Aria2 failed ({hint}): {msg}"));
                }
                return Err(format!("Aria2 failed: {msg}"));
            }
            "removed" => {
                return Err("Cancelled by user".to_string());
            }
            _ => {}
        }

        tokio::select! {
            _ = rescale_notify.notified() => {},
            _ = tokio::time::sleep(Duration::from_millis(800)) => {},
        }
    }
}

pub fn unique_filename(dir: &Path, desired: &str) -> String {
    if !dir.join(desired).exists() {
        return desired.to_string();
    }
    let (stem, ext) = match desired.rsplit_once('.') {
        Some((s, e)) => (s, format!(".{e}")),
        None => (desired, String::new()),
    };
    for i in 1..1000 {
        let candidate = format!("{stem}_{i}{ext}");
        if !dir.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{stem}_{}{ext}", Utc::now().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_token_injection_replaces_stale_token_and_handles_multicall() {
        let mut single = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "aria2.tellActive",
            "params": ["token:stale", ["gid"]]
        });
        inject_token_into_rpc_call(&mut single, Some("Secret123")).unwrap();
        assert_eq!(single["params"], json!(["token:Secret123", ["gid"]]));

        let mut lm = json!({
            "jsonrpc": "2.0",
            "id": "lm",
            "method": "system.listMethods",
            "params": []
        });
        inject_token_into_rpc_call(&mut lm, Some("Secret123")).unwrap();
        assert_eq!(lm["params"], json!([]));

        let mut mc = json!({
            "jsonrpc": "2.0",
            "id": "2",
            "method": "system.multicall",
            "params": [[
                {"methodName": "aria2.getVersion", "params": []},
                {"methodName": "aria2.getGlobalStat", "params": ["token:old"]}
            ]]
        });
        inject_token_into_rpc_call(&mut mc, Some("Secret123")).unwrap();
        assert_eq!(mc["params"][0][0]["params"], json!(["token:Secret123"]));
        assert_eq!(mc["params"][0][1]["params"], json!(["token:Secret123"]));
    }

    #[test]
    fn rpc_blocks_dangerous_hook_and_secret_options() {
        let mut bad = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "aria2.changeGlobalOption",
            "params": [{"on-download-complete": "/tmp/pwn.sh"}]
        });
        assert!(inject_token_into_rpc_call(&mut bad, Some("Secret123")).is_err());

        let mut bad_add = json!({
            "jsonrpc": "2.0",
            "id": "2",
            "method": "aria2.addUri",
            "params": [["https://example.com/a"], {"rpc-secret": "evil"}]
        });
        assert!(inject_token_into_rpc_call(&mut bad_add, Some("Secret123")).is_err());

        let safe = filter_safe_options(
            &json!({
                "seed-time": 0,
                "on-download-complete": "/bin/sh",
                "rpc-secret": "x",
                "enable-http-keep-alive": false,
                "max-overall-download-limit": "5M"
            }),
            MUTABLE_GLOBAL_OPTIONS,
        );
        assert_eq!(safe.get("seed-time"), Some(&json!("0")));
        assert_eq!(safe.get("enable-http-keep-alive"), Some(&json!("false")));
        assert_eq!(safe.get("max-overall-download-limit"), Some(&json!("5M")));
        assert!(!safe.contains_key("on-download-complete"));
        assert!(!safe.contains_key("rpc-secret"));
    }

    #[test]
    fn error_hints_and_metadata_detection() {
        assert!(aria2_error_hint("22", "The response status is not successful. status=403").contains("403"));
        assert!(aria2_error_hint("9", "").contains("disk space"));
        assert_eq!(
            relative_to_download_dir(Path::new("/home/ubuntu/downloads"), "/home/ubuntu/downloads/Linux/ubuntu.iso"),
            Some("Linux/ubuntu.iso".to_string())
        );
        assert_eq!(
            relative_to_download_dir(Path::new("/home/ubuntu/downloads"), "[METADATA]abc"),
            None
        );

        let meta_task = json!({
            "gid": "1111",
            "status": "complete",
            "infoHash": "abcdef",
            "followedBy": ["2222"],
            "files": [{"path": "[METADATA]abcdef", "uris": []}]
        });
        assert!(task_is_metadata(&meta_task));
        assert!(task_is_torrent(&meta_task));
        let enriched = enrich_task_value(Path::new("/home/ubuntu/downloads"), meta_task);
        assert_eq!(enriched["is_metadata"], json!(true));
        assert_eq!(enriched["is_torrent"], json!(true));
        assert!(enriched["rel_path"].is_null());
    }
}
