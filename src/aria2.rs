use crate::hls::{compute_file_hashes, probe_media_streams};
use crate::models::{DownloadJob, DownloadOutcome, JobStatus};
use crate::ssrf::{sanitize_filename, sanitize_headers, validate_public_url};
use chrono::Utc;
use reqwest::Client;
use serde_json::{json, Value};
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

async fn aria2_rpc(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    id: &str,
    method: &str,
    params: Vec<Value>,
) -> Result<Value, String> {
    let mut full_params = Vec::with_capacity(params.len() + 1);
    if !rpc_secret.trim().is_empty() {
        full_params.push(json!(format!("token:{rpc_secret}")));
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

pub async fn purge_existing_aria2_target(
    client: &Client,
    rpc_url: &str,
    rpc_secret: &str,
    target_path: &Path,
) {
    let target_str = target_path.to_string_lossy();
    let mut matching_gids: Vec<String> = Vec::new();
    let keys = json!(["gid", "files"]);

    if let Ok(v) = aria2_rpc(client, rpc_url, rpc_secret, "active", "aria2.tellActive", vec![keys.clone()]).await {
        collect_matching_gids(&v["result"], &target_str, &mut matching_gids);
    }
    if let Ok(v) = aria2_rpc(client, rpc_url, rpc_secret, "waiting", "aria2.tellWaiting", vec![json!(0), json!(200), keys.clone()]).await {
        collect_matching_gids(&v["result"], &target_str, &mut matching_gids);
    }
    if let Ok(v) = aria2_rpc(client, rpc_url, rpc_secret, "stopped_or_paused", "aria2.tellStopped", vec![json!(0), json!(200), keys]).await {
        collect_matching_gids(&v["result"], &target_str, &mut matching_gids);
    }

    for stale_gid in matching_gids {
        let _ = aria2_rpc(client, rpc_url, rpc_secret, "purge_rm", "aria2.forceRemove", vec![json!(stale_gid)]).await;
        let _ = aria2_rpc(client, rpc_url, rpc_secret, "purge_res", "aria2.removeDownloadResult", vec![json!(stale_gid)]).await;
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
                if files.iter().any(|f| f["path"].as_str() == Some(target_str)) {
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
    out_name: &str,
    conns: usize,
    start_paused: bool,
    aria_headers: &[String],
) -> Result<String, String> {
    let conns_s = conns.clamp(1, 16).to_string();
    let val = aria2_rpc(
        client,
        rpc_url,
        rpc_secret,
        job_id,
        "aria2.addUri",
        vec![
            json!([url]),
            json!({
                "dir": download_dir.to_string_lossy(),
                "out": out_name,
                "split": conns_s,
                "max-connection-per-server": conns_s,
                "min-split-size": "1M",
                "continue": "true",
                "pause": if start_paused { "true" } else { "false" },
                "header": aria_headers,
            }),
        ],
    )
    .await?;
    val["result"]
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| "Aria2 did not return GID".to_string())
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
    let validated = validate_public_url(&raw_url).await?;
    let safe_headers = sanitize_headers(&raw_headers);

    let fallback_name = validated
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .unwrap_or("download.mp4");
    let out_name = match resume_target {
        Some(prev)
            if !prev.is_empty()
                && !prev.contains('/')
                && !prev.contains('\\')
                && !prev.contains("..")
                && download_dir.join(format!("{prev}.aria2")).exists() =>
        {
            prev
        }
        _ => unique_filename(
            &download_dir,
            &sanitize_filename(desired_name.as_deref().unwrap_or(fallback_name), ""),
        ),
    };

    let mut aria_headers = Vec::new();
    for (k, v) in safe_headers.iter() {
        if let Ok(val) = v.to_str() {
            aria_headers.push(format!("{}: {}", k.as_str(), val));
        }
    }

    let target_full_path = download_dir.join(&out_name);
    purge_existing_aria2_target(&client, &rpc_url, &rpc_secret, &target_full_path).await;

    let mut active_conns = desired_connections.load(Ordering::Relaxed).clamp(1, 16);
    let initial_pause = pause_flag.load(Ordering::Relaxed);
    let mut gid = aria2_add_uri(
        &client,
        &rpc_url,
        &rpc_secret,
        &job_id,
        validated.as_str(),
        &download_dir,
        &out_name,
        active_conns,
        initial_pause,
        &aria_headers,
    )
    .await?;

    let out_name_for_update = out_name.clone();
    on_update(Box::new(move |job| {
        job.status = if initial_pause { JobStatus::Paused } else { JobStatus::Downloading };
        job.connections = active_conns;
        job.resolved_mode = format!("aria2 ({active_conns}x)");
        job.temp_target = Some(out_name_for_update);
        job.updated_at = Utc::now().to_rfc3339();
    }));

    let mut was_paused = initial_pause;
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            let _ = aria2_rpc(&client, &rpc_url, &rpc_secret, "cancel", "aria2.forceRemove", vec![json!(gid)]).await;
            let _ = aria2_rpc(&client, &rpc_url, &rpc_secret, "cancel_res", "aria2.removeDownloadResult", vec![json!(gid)]).await;
            let _ = tokio::fs::remove_file(download_dir.join(&out_name)).await;
            let _ = tokio::fs::remove_file(download_dir.join(format!("{out_name}.aria2"))).await;
            return Err("Cancelled by user".to_string());
        }

        let want_pause = pause_flag.load(Ordering::Relaxed);
        let target_conns = desired_connections.load(Ordering::SeqCst).clamp(1, 16);
        if target_conns != active_conns {
            let _ = aria2_rpc(&client, &rpc_url, &rpc_secret, "rescale_pause", "aria2.forcePause", vec![json!(gid)]).await;
            let mut observed_status = String::new();
            for _ in 0..15 {
                if let Ok(st_val) = aria2_rpc(&client, &rpc_url, &rpc_secret, "st", "aria2.tellStatus", vec![json!(gid), json!(["status"])]).await {
                    observed_status = st_val["result"]["status"].as_str().unwrap_or("").to_string();
                    if matches!(observed_status.as_str(), "paused" | "complete" | "error" | "removed") {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if observed_status != "complete" && observed_status != "error" && observed_status != "removed" {
                if observed_status == "paused" && download_dir.join(format!("{out_name}.aria2")).exists() {
                    let _ = aria2_rpc(&client, &rpc_url, &rpc_secret, "rescale_rm", "aria2.forceRemove", vec![json!(gid)]).await;
                    let _ = aria2_rpc(&client, &rpc_url, &rpc_secret, "rescale_rm_res", "aria2.removeDownloadResult", vec![json!(gid)]).await;
                    gid = aria2_add_uri(
                        &client,
                        &rpc_url,
                        &rpc_secret,
                        &job_id,
                        validated.as_str(),
                        &download_dir,
                        &out_name,
                        target_conns,
                        want_pause,
                        &aria_headers,
                    )
                    .await?;
                    was_paused = want_pause;
                } else {
                    let conns_s = target_conns.to_string();
                    let _ = aria2_rpc(
                        &client,
                        &rpc_url,
                        &rpc_secret,
                        "opt",
                        "aria2.changeOption",
                        vec![
                            json!(gid),
                            json!({"split": conns_s, "max-connection-per-server": conns_s}),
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

        let want_pause = pause_flag.load(Ordering::Relaxed);
        if want_pause != was_paused {
            was_paused = want_pause;
            let rpc_method = if want_pause { "aria2.forcePause" } else { "aria2.unpause" };
            let _ = aria2_rpc(&client, &rpc_url, &rpc_secret, "pause_toggle", rpc_method, vec![json!(gid)]).await;
            on_update(Box::new(move |job| {
                job.status = if want_pause { JobStatus::Paused } else { JobStatus::Downloading };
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
            vec![
                json!(gid),
                json!(["status", "totalLength", "completedLength", "downloadSpeed", "errorMessage", "files"]),
            ],
        )
        .await?;
        let res = &status_json["result"];
        let st = res["status"].as_str().unwrap_or("");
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

        let pct = if total > 0 {
            ((done as f64) / (total as f64)) * 100.0
        } else {
            0.0
        };

        on_update(Box::new(move |job| {
            job.bytes_downloaded = done;
            job.total_bytes = if total > 0 { Some(total) } else { None };
            job.speed_bps = speed;
            job.progress_pct = pct.min(100.0);
            job.updated_at = Utc::now().to_rfc3339();
        }));

        match st {
            "complete" => {
                let actual_path = res["files"][0]["path"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| download_dir.join(&out_name));
                let file_name = actual_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&out_name)
                    .to_string();
                let (size, crc32_hex, sha256_hex) = compute_file_hashes(&actual_path).await?;
                if total > 0 && size != total {
                    return Err(format!(
                        "Verification failed: expected {total} bytes, got {size} bytes"
                    ));
                }
                let stream_summary = probe_media_streams(&actual_path).await.ok().map(|(s, _)| s);
                return Ok(DownloadOutcome {
                    file_name,
                    file_size: size,
                    crc32: Some(crc32_hex),
                    sha256: Some(sha256_hex),
                    verified_bytes: Some(size),
                    verified_streams: stream_summary,
                });
            }
            "error" => {
                let msg = res["errorMessage"].as_str().unwrap_or("Aria2 download error");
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
