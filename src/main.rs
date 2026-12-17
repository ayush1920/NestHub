mod aria2;
mod auth;
mod hls;
mod models;
mod ssrf;

use crate::aria2::{purge_existing_aria2_target, run_aria2_download};
use crate::auth::{AuthManager, AuthUser, HasAuth, SESSION_COOKIE_NAME, SESSION_TTL_SECS};
use crate::hls::{inspect_media_url, looks_like_hls, run_ffmpeg_direct, run_parallel_hls_or_fallback};
use crate::models::{
    AppConfig, CreateDownloadRequest, DownloadJob, DownloadMode, DownloadOutcome, InspectRequest,
    JobStatus, ResumeDownloadRequest, UpdateConnectionsRequest,
};
use crate::ssrf::validate_public_url;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Redirect, Response,
    },
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Utc;
use futures::stream::{self, Stream};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
    sync::{broadcast, mpsc, Mutex, Notify, RwLock},
};
use tokio_util::io::ReaderStream;

const LOGIN_HTML: &str = include_str!("../static/login.html");
const INDEX_HTML: &str = include_str!("../static/index.html");
const DEFAULT_USERSCRIPT_JS: &str = include_str!("../userscript/nesthub-hls.user.js");

#[derive(Clone, Serialize)]
struct TelemetrySample {
    active_count: usize,
    speed_bps: u64,
    health_pct: f64,
}

#[derive(Clone)]
struct JobControl {
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    rescale: Arc<Notify>,
}

#[derive(Clone)]
struct AppState {
    config: AppConfig,
    auth: Arc<AuthManager>,
    client: Client,
    jobs: Arc<RwLock<Vec<DownloadJob>>>,
    controls: Arc<RwLock<HashMap<String, JobControl>>>,
    history: Arc<Mutex<VecDeque<TelemetrySample>>>,
    peak_speed_bps: Arc<AtomicU64>,
    events_tx: broadcast::Sender<String>,
}

impl HasAuth for AppState {
    fn auth(&self) -> &Arc<AuthManager> {
        &self.auth
    }
}

#[derive(Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct FileDownloadQuery {
    dl: Option<u8>,
}

#[derive(Deserialize)]
struct DeleteJobQuery {
    delete_file: Option<bool>,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "NestHub v{} — Self-hosted HLS & concurrent media workbench\n\
             \n\
             USAGE:\n\
               nesthub [--setup] [--help] [--version]\n\
             \n\
             FLAGS:\n\
               --setup       Prompt interactively to set operator username & password\n\
               -h, --help    Show this help message\n\
               -V, --version Print version\n\
             \n\
             ENVIRONMENT VARIABLES:\n\
               NESTHUB_BIND          Listen address (default: 127.0.0.1:8090)\n\
               NESTHUB_USER          Operator username (default: root)\n\
               NESTHUB_PASS          Operator password (default: Password@1234)\n\
               NESTHUB_DOWNLOAD_DIR  Completed media output folder (default: ./downloads)\n\
               NESTHUB_DATA_DIR      Database/session/credentials folder (default: ./data)\n\
               NESTHUB_TEMP_DIR      Temporary segment workspace (default: OS temp/nesthub)\n\
               ARIA2_RPC_URL         Aria2 JSON-RPC endpoint (default: http://127.0.0.1:6800/jsonrpc)\n\
               ARIA2_RPC_SECRET      Optional Aria2 RPC secret token (default: empty)\n",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("nesthub v{}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let force_setup = args.iter().any(|a| a == "--setup" || a == "--reset-password");

    let config = AppConfig::from_env();
    std::fs::create_dir_all(&config.download_dir).expect("create download_dir");
    std::fs::create_dir_all(&config.data_dir).expect("create data_dir");
    std::fs::create_dir_all(&config.temp_dir).expect("create temp_dir");

    let auth = Arc::new(
        AuthManager::load_or_init(
            &config.data_dir,
            config.username.clone(),
            config.password.clone(),
            config.env_user_set,
            config.env_pass_set,
            force_setup,
        )
        .expect("init auth manager"),
    );

    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .pool_max_idle_per_host(16)
        .build()
        .expect("build reqwest client");

    let jobs_path = config.data_dir.join("jobs.json");
    let mut loaded_jobs: Vec<DownloadJob> = std::fs::read_to_string(&jobs_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut active_job_ids = std::collections::HashSet::with_capacity(loaded_jobs.len());
    for j in &mut loaded_jobs {
        active_job_ids.insert(j.id.clone());
        if matches!(
            j.status,
            JobStatus::Queued
                | JobStatus::Inspecting
                | JobStatus::Downloading
                | JobStatus::Paused
                | JobStatus::Muxing
        ) {
            j.status = JobStatus::Failed;
            j.speed_bps = 0;
            j.error = Some("Interrupted by server restart (partial segments preserved for resume)".to_string());
            j.updated_at = Utc::now().to_rfc3339();
        }
    }

    // Prune orphaned temp_dir folders whose job ID is no longer in jobs.json
    if let Ok(mut rd) = tokio::fs::read_dir(&config.temp_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("job_") && !active_job_ids.contains(&name) {
                let _ = tokio::fs::remove_dir_all(entry.path()).await;
            }
        }
    }

    let (events_tx, _) = broadcast::channel::<String>(256);
    let mut initial_hist = VecDeque::with_capacity(14);
    for _ in 0..14 {
        initial_hist.push_back(TelemetrySample {
            active_count: 0,
            speed_bps: 0,
            health_pct: 100.0,
        });
    }
    let operator_name = auth.username().to_string();
    let state = AppState {
        config: config.clone(),
        auth,
        client,
        jobs: Arc::new(RwLock::new(loaded_jobs)),
        controls: Arc::new(RwLock::new(HashMap::new())),
        history: Arc::new(Mutex::new(initial_hist)),
        peak_speed_bps: Arc::new(AtomicU64::new(0)),
        events_tx,
    };
    persist_jobs(&state).await;

    {
        let sampler_state = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(2));
            loop {
                ticker.tick().await;
                let sample = record_telemetry_sample(&sampler_state).await;
                if sample.active_count > 0 {
                    let stats = collect_stats_snapshot(&sampler_state).await;
                    let _ = sampler_state
                        .events_tx
                        .send(json!({"type": "stats", "stats": stats}).to_string());
                }
            }
        });
    }

    let app = Router::new()
        .route("/", get(serve_dashboard))
        .route("/login", get(serve_login))
        .route("/api/login", post(api_login))
        .route("/api/logout", post(api_logout))
        .route("/api/auth/me", get(api_auth_me))
        .route("/api/auth/token", get(api_auth_token))
        .route("/api/inspect", post(api_inspect))
        .route("/api/stats", get(api_get_stats))
        .route("/api/downloads", get(api_list_downloads).post(api_create_download))
        .route("/api/downloads/{id}/cancel", post(api_cancel_download))
        .route("/api/downloads/{id}/pause", post(api_pause_download))
        .route("/api/downloads/{id}/resume", post(api_resume_download))
        .route("/api/downloads/{id}/retry", post(api_retry_download))
        .route("/api/downloads/{id}/connections", post(api_update_connections))
        .route("/api/downloads/{id}", delete(api_delete_download))
        .route("/api/events", get(api_sse_events))
        .route("/api/files/{name}", get(api_serve_file).delete(api_delete_file))
        .route("/api/userscript", get(api_serve_userscript))
        .route("/api/vpn/status", get(api_vpn_status))
        .route("/api/vpn/config", get(api_vpn_config))
        .route("/api/vpn/qr", get(api_vpn_qr))
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.bind_addr)
        .await
        .expect("bind tcp listener");
    println!(
        "NestHub v{} listening on http://{} (operator: {})",
        env!("CARGO_PKG_VERSION"),
        config.bind_addr,
        operator_name
    );
    axum::serve(listener, app).await.expect("serve axum");
}

async fn persist_jobs(state: &AppState) {
    let jobs = state.jobs.read().await.clone();
    if let Ok(raw) = serde_json::to_string_pretty(&jobs) {
        let tmp = state.config.data_dir.join("jobs.json.tmp");
        let target = state.config.data_dir.join("jobs.json");
        if tokio::fs::write(&tmp, raw).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, &target).await;
        }
    }
}

fn broadcast_state(state: &AppState, job: &DownloadJob) {
    if let Ok(msg) = serde_json::to_string(&json!({"type": "job", "job": job})) {
        let _ = state.events_tx.send(msg);
    }
}

async fn serve_login(headers: HeaderMap, State(state): State<AppState>) -> Response {
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == SESSION_COOKIE_NAME && state.auth.verify_token(v.trim()).is_some() {
                    return Redirect::to("/").into_response();
                }
            }
        }
    }
    Html(LOGIN_HTML).into_response()
}

async fn serve_dashboard(headers: HeaderMap, State(state): State<AppState>) -> Response {
    let mut parts_ok = false;
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == SESSION_COOKIE_NAME && state.auth.verify_token(v.trim()).is_some() {
                    parts_ok = true;
                    break;
                }
            }
        }
    }
    if !parts_ok {
        return Redirect::to("/login").into_response();
    }
    Html(INDEX_HTML).into_response()
}

async fn api_login(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(body): Json<LoginBody>,
) -> Response {
    if !state.auth.verify_credentials(&body.username, &body.password) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid username or password"})),
        )
            .into_response();
    }
    let token = match state.auth.issue_token(&body.username) {
        Ok(t) => t,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e})),
            )
                .into_response();
        }
    };

    let is_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    let secure_attr = if is_https { "; Secure" } else { "" };
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}{secure_attr}"
    );

    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        Json(json!({"ok": true, "user": body.username, "token": token})),
    )
        .into_response()
}

async fn api_logout(headers: HeaderMap) -> Response {
    let is_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    let secure_attr = if is_https { "; Secure" } else { "" };
    let cookie =
        format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure_attr}");
    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        Json(json!({"ok": true})),
    )
        .into_response()
}

async fn api_auth_me(user: AuthUser) -> impl IntoResponse {
    Json(json!({"authenticated": true, "user": user.username}))
}

async fn api_auth_token(user: AuthUser) -> impl IntoResponse {
    Json(json!({"authenticated": true, "user": user.username, "token": user.token}))
}

async fn api_serve_userscript(_user: AuthUser) -> Response {
    let override_path = std::env::var("NESTHUB_USERSCRIPT_PATH")
        .or_else(|_| std::env::var("HLS_USERSCRIPT_PATH"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let local = Path::new("userscript/nesthub-hls.user.js");
            local.exists().then(|| local.to_string_lossy().into_owned())
        });

    let js = match override_path {
        Some(p) => tokio::fs::read_to_string(&p)
            .await
            .unwrap_or_else(|_| DEFAULT_USERSCRIPT_JS.to_string()),
        None => DEFAULT_USERSCRIPT_JS.to_string(),
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/javascript; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"nesthub-hls.user.js\"",
        )
        .body(axum::body::Body::from(js))
        .unwrap()
}

fn vpn_config_path() -> Option<String> {
    std::env::var("NESTHUB_WG_CONFIG_PATH")
        .or_else(|_| std::env::var("HLS_WG_CONFIG_PATH"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_client_ip(headers: &HeaderMap) -> String {
    for key in ["cf-connecting-ip", "x-real-ip", "x-forwarded-for"] {
        if let Some(raw) = headers.get(key).and_then(|v| v.to_str().ok()) {
            let first = raw.split(',').next().unwrap_or("").trim();
            if !first.is_empty() {
                return first.to_string();
            }
        }
    }
    String::new()
}

async fn api_vpn_status(_user: AuthUser, headers: HeaderMap) -> impl IntoResponse {
    let public_ip = std::env::var("NESTHUB_PUBLIC_IP")
        .or_else(|_| std::env::var("HLS_PUBLIC_IP"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let client_ip = extract_client_ip(&headers);
    let via_vm = !public_ip.is_empty() && !client_ip.is_empty() && client_ip == public_ip;
    let configured = match vpn_config_path() {
        Some(path) => tokio::fs::try_exists(path).await.unwrap_or(false),
        None => false,
    };
    let endpoint = if public_ip.is_empty() {
        String::new()
    } else {
        format!("{public_ip}:51820")
    };
    Json(json!({
        "via_vm": via_vm,
        "client_ip": client_ip,
        "vm_ip": public_ip,
        "endpoint": endpoint,
        "protocol": "wireguard",
        "configured": configured
    }))
}

async fn api_vpn_config(_user: AuthUser) -> Response {
    let Some(path) = vpn_config_path() else {
        return (StatusCode::NOT_FOUND, "WireGuard tunnel is not configured").into_response();
    };
    match tokio::fs::read_to_string(path).await {
        Ok(cfg) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"nesthub-vpn.conf\"",
            )
            .body(axum::body::Body::from(cfg))
            .unwrap(),
        Err(_) => (StatusCode::NOT_FOUND, "WireGuard profile not found").into_response(),
    }
}

async fn api_vpn_qr(_user: AuthUser) -> Response {
    let Some(path) = vpn_config_path() else {
        return (StatusCode::NOT_FOUND, "WireGuard tunnel is not configured").into_response();
    };
    let cfg = match tokio::fs::read(path).await {
        Ok(c) => c,
        Err(_) => return (StatusCode::NOT_FOUND, "WireGuard profile not found").into_response(),
    };
    let mut child = match tokio::process::Command::new("qrencode")
        .arg("-t")
        .arg("SVG")
        .arg("-l")
        .arg("M")
        .arg("-m")
        .arg("2")
        .arg("-o")
        .arg("-")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("qrencode spawn failed: {e}"),
            )
                .into_response()
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(&cfg).await;
    }

    match child.wait_with_output().await {
        Ok(out) if out.status.success() => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(axum::body::Body::from(out.stdout))
            .unwrap(),
        Ok(out) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("qr error: {e}")).into_response(),
    }
}

async fn api_inspect(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<InspectRequest>,
) -> Response {
    match inspect_media_url(&state.client, &body.url, &body.headers).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn dir_size_recursive(dir: &Path, depth: u8) -> u64 {
    if depth == 0 {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if let Ok(meta) = entry.metadata().await {
                if meta.is_file() {
                    total = total.saturating_add(meta.len());
                } else if meta.is_dir() && depth > 1 {
                    let sub_path = entry.path();
                    if let Ok(mut sub) = tokio::fs::read_dir(&sub_path).await {
                        while let Ok(Some(se)) = sub.next_entry().await {
                            if let Ok(sm) = se.metadata().await {
                                if sm.is_file() {
                                    total = total.saturating_add(sm.len());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    total
}

async fn disk_space_for(dir: &Path) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        let out = match tokio::process::Command::new("df")
            .arg("-k")
            .arg("-P")
            .arg(dir)
            .output()
            .await
        {
            Ok(o) if o.status.success() => o,
            _ => return (0, 0, 0),
        };
        let txt = String::from_utf8_lossy(&out.stdout);
        for line in txt.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 4 {
                let total = cols[1].parse::<u64>().unwrap_or(0).saturating_mul(1024);
                let used = cols[2].parse::<u64>().unwrap_or(0).saturating_mul(1024);
                let avail = cols[3].parse::<u64>().unwrap_or(0).saturating_mul(1024);
                return (total, used, avail);
            }
        }
        (0, 0, 0)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        (0, 0, 0)
    }
}

async fn compute_live_metrics(state: &AppState) -> (usize, usize, u64, f64, usize) {
    let jobs = state.jobs.read().await;
    let mut active_count = 0usize;
    let mut paused_count = 0usize;
    let mut active_conns = 0usize;
    let mut total_speed = 0u64;
    let mut seg_done = 0usize;
    let mut seg_skip = 0usize;

    for j in jobs.iter() {
        if matches!(
            j.status,
            JobStatus::Queued | JobStatus::Inspecting | JobStatus::Downloading | JobStatus::Muxing
        ) {
            active_count += 1;
            active_conns += j.connections;
            total_speed = total_speed.saturating_add(j.speed_bps);
        } else if j.status == JobStatus::Paused {
            paused_count += 1;
        }
        if j.segments_done > 0 {
            seg_done += j.segments_done;
            seg_skip += j.segments_skipped;
        }
    }

    let avg_conns = if active_count > 0 {
        (active_conns as f64 / active_count as f64).round() as usize
    } else {
        0
    };
    let health_total = seg_done + seg_skip;
    let health_pct = if health_total > 0 {
        ((seg_done as f64 / health_total as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        100.0
    };
    (active_count, paused_count, total_speed, health_pct, avg_conns)
}

async fn record_telemetry_sample(state: &AppState) -> TelemetrySample {
    let (active_count, _paused, speed_bps, health_pct, _avg) = compute_live_metrics(state).await;
    let mut prev_peak = state.peak_speed_bps.load(Ordering::Relaxed);
    while speed_bps > prev_peak {
        match state.peak_speed_bps.compare_exchange_weak(
            prev_peak,
            speed_bps,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => prev_peak = actual,
        }
    }
    let sample = TelemetrySample {
        active_count,
        speed_bps,
        health_pct,
    };
    let mut hist = state.history.lock().await;
    if hist.len() >= 14 {
        hist.pop_front();
    }
    hist.push_back(sample.clone());
    sample
}

async fn collect_stats_snapshot(state: &AppState) -> Value {
    let (active_count, paused_count, total_speed, health_pct, avg_conns) =
        compute_live_metrics(state).await;
    let mut media_bytes = 0u64;
    let mut other_bytes = 0u64;
    let mut file_count = 0usize;

    if let Ok(mut entries) = tokio::fs::read_dir(&state.config.download_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if let Ok(meta) = entry.metadata().await {
                if meta.is_file() {
                    file_count += 1;
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if name.ends_with(".mp4")
                        || name.ends_with(".mkv")
                        || name.ends_with(".webm")
                        || name.ends_with(".mov")
                        || name.ends_with(".m4v")
                        || name.ends_with(".ts")
                    {
                        media_bytes = media_bytes.saturating_add(meta.len());
                    } else {
                        other_bytes = other_bytes.saturating_add(meta.len());
                    }
                }
            }
        }
    }

    let library_bytes = media_bytes.saturating_add(other_bytes);
    let temp_bytes = dir_size_recursive(&state.config.temp_dir, 2).await;
    let (disk_total, disk_used, disk_free) = disk_space_for(&state.config.download_dir).await;
    let peak_speed = state.peak_speed_bps.load(Ordering::Relaxed);
    let hist: Vec<TelemetrySample> = state.history.lock().await.iter().cloned().collect();

    let jobs = state.jobs.read().await;
    let mut job_bars: Vec<Value> = jobs
        .iter()
        .take(12)
        .map(|j| {
            let total_seg_checks = j.segments_done + j.segments_skipped;
            let ratio = if total_seg_checks > 0 {
                (j.segments_done as f64) / (total_seg_checks as f64)
            } else if j.status == JobStatus::Failed {
                0.25
            } else {
                1.0
            };
            let tone = match j.status {
                JobStatus::Failed | JobStatus::Cancelled => "err",
                _ if j.segments_skipped > 0 => "warn",
                _ => "ok",
            };
            json!({ "ratio": (ratio * 100.0).clamp(15.0, 100.0), "tone": tone })
        })
        .collect();
    job_bars.reverse();

    json!({
        "active_count": active_count,
        "paused_count": paused_count,
        "avg_connections": avg_conns,
        "total_speed_bps": total_speed,
        "peak_speed_bps": peak_speed,
        "health_pct": health_pct,
        "library_bytes": library_bytes,
        "media_bytes": media_bytes,
        "other_bytes": other_bytes,
        "temp_bytes": temp_bytes,
        "file_count": file_count,
        "disk_total_bytes": disk_total,
        "disk_used_bytes": disk_used,
        "disk_free_bytes": disk_free,
        "history": hist,
        "segment_bars": job_bars,
    })
}

async fn api_get_stats(_user: AuthUser, State(state): State<AppState>) -> impl IntoResponse {
    Json(collect_stats_snapshot(&state).await)
}

async fn api_list_downloads(_user: AuthUser, State(state): State<AppState>) -> impl IntoResponse {
    let jobs = state.jobs.read().await.clone();
    let mut disk_files = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(&state.config.download_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if let Ok(meta) = entry.metadata().await {
                if meta.is_file() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let modified = meta
                        .modified()
                        .ok()
                        .map(|t| chrono::DateTime::<Utc>::from(t).to_rfc3339())
                        .unwrap_or_default();
                    disk_files.push(json!({
                        "name": name,
                        "size": meta.len(),
                        "modified_at": modified
                    }));
                }
            }
        }
    }
    disk_files.sort_by(|a, b| {
        b["modified_at"]
            .as_str()
            .unwrap_or("")
            .cmp(a["modified_at"].as_str().unwrap_or(""))
    });
    let stats = collect_stats_snapshot(&state).await;
    Json(json!({"jobs": jobs, "files": disk_files, "stats": stats}))
}

async fn enqueue_download_job(state: &AppState, body: CreateDownloadRequest) -> Result<DownloadJob, String> {
    validate_public_url(&body.url).await?;

    let connections = body.connections.unwrap_or(8).clamp(1, 16);
    let now = Utc::now().to_rfc3339();
    let id = format!(
        "job_{}_{}",
        Utc::now().timestamp_millis(),
        state.jobs.read().await.len() + 1
    );

    let title = body
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            url::Url::parse(&body.url)
                .ok()
                .and_then(|u| {
                    u.path_segments()
                        .and_then(|mut s| s.next_back())
                        .map(ToString::to_string)
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "video".to_string())
        });

    let job = DownloadJob {
        id: id.clone(),
        url: body.url.clone(),
        title: title.clone(),
        filename: body.filename.clone().unwrap_or_else(|| title.clone()),
        mode: body.mode.clone(),
        resolved_mode: format!("{:?}", body.mode).to_lowercase(),
        status: JobStatus::Queued,
        connections,
        segments_total: 0,
        segments_done: 0,
        segments_skipped: 0,
        bytes_downloaded: 0,
        total_bytes: None,
        speed_bps: 0,
        progress_pct: 0.0,
        error: None,
        output_file: None,
        output_size: None,
        created_at: now.clone(),
        updated_at: now,
        temp_target: None,
        crc32: None,
        sha256: None,
        verified_bytes: None,
        verified_streams: None,
        headers: body.headers.clone().unwrap_or_default(),
    };

    {
        let mut jobs = state.jobs.write().await;
        jobs.insert(0, job.clone());
        if jobs.len() > 200 {
            jobs.truncate(200);
        }
    }
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let pause_flag = Arc::new(AtomicBool::new(false));
    let conns_atomic = Arc::new(AtomicUsize::new(connections));
    let rescale_notify = Arc::new(Notify::new());
    state.controls.write().await.insert(
        id.clone(),
        JobControl {
            cancel: cancel_flag.clone(),
            pause: pause_flag.clone(),
            connections: conns_atomic.clone(),
            rescale: rescale_notify.clone(),
        },
    );
    persist_jobs(state).await;
    broadcast_state(state, &job);

    let st = state.clone();
    let job_id = id;
    tokio::spawn(async move {
        execute_job(
            st,
            job_id,
            body,
            None,
            false,
            conns_atomic,
            rescale_notify,
            cancel_flag,
            pause_flag,
        )
        .await;
    });

    Ok(job)
}

async fn api_create_download(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<CreateDownloadRequest>,
) -> Response {
    match enqueue_download_job(&state, body).await {
        Ok(job) => (StatusCode::CREATED, Json(json!({"ok": true, "job": job}))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn restart_existing_job(
    state: &AppState,
    id: String,
    patch: Option<ResumeDownloadRequest>,
    allow_resume: bool,
) -> Response {
    let mut next_url_override: Option<String> = None;
    let mut next_headers_override: Option<HashMap<String, String>> = None;

    if let Some(ref p) = patch {
        if let Some(ref u) = p.url {
            let trimmed = u.trim();
            if !trimmed.is_empty() {
                if let Err(e) = validate_public_url(trimmed).await {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
                }
                next_url_override = Some(trimmed.to_string());
            }
        }
        if let Some(ref h) = p.headers {
            next_headers_override = Some(h.clone());
        }
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let pause_flag = Arc::new(AtomicBool::new(false));
    let conns_atomic = Arc::new(AtomicUsize::new(8));
    let rescale_notify = Arc::new(Notify::new());

    let (prev_temp_target, job) = {
        let mut controls = state.controls.write().await;
        if controls.contains_key(&id) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Job is still running"})),
            )
                .into_response();
        }
        let mut jobs = state.jobs.write().await;
        let Some(j) = jobs.iter_mut().find(|j| j.id == id) else {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "Job not found"}))).into_response();
        };
        if matches!(
            j.status,
            JobStatus::Queued
                | JobStatus::Inspecting
                | JobStatus::Downloading
                | JobStatus::Paused
                | JobStatus::Muxing
        ) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Job is still running"})),
            )
                .into_response();
        }
        let prev = j.temp_target.clone();
        if let Some(u) = next_url_override {
            j.url = u;
        }
        if let Some(h) = next_headers_override {
            j.headers = h;
        }
        if !allow_resume {
            j.segments_done = 0;
            j.segments_skipped = 0;
            j.bytes_downloaded = 0;
            j.progress_pct = 0.0;
            j.temp_target = None;
            j.output_file = None;
            j.output_size = None;
            j.crc32 = None;
            j.sha256 = None;
            j.verified_bytes = None;
            j.verified_streams = None;
        }
        j.status = JobStatus::Queued;
        j.error = None;
        j.speed_bps = 0;
        j.updated_at = Utc::now().to_rfc3339();
        let connections = j.connections.clamp(1, 16);
        conns_atomic.store(connections, Ordering::Relaxed);
        controls.insert(
            id.clone(),
            JobControl {
                cancel: cancel_flag.clone(),
                pause: pause_flag.clone(),
                connections: conns_atomic.clone(),
                rescale: rescale_notify.clone(),
            },
        );
        (prev, j.clone())
    };
    persist_jobs(state).await;
    broadcast_state(state, &job);

    let connections = job.connections.clamp(1, 16);
    let req = CreateDownloadRequest {
        url: job.url.clone(),
        filename: if job.filename.trim().is_empty() {
            None
        } else {
            Some(job.filename.clone())
        },
        mode: job.mode.clone(),
        connections: Some(connections),
        headers: if job.headers.is_empty() {
            None
        } else {
            Some(job.headers.clone())
        },
    };
    let st = state.clone();
    let jid = id;
    tokio::spawn(async move {
        if !allow_resume {
            cleanup_job_partial_artifacts(&st, &jid, prev_temp_target.as_deref()).await;
        }
        let resume_target = if allow_resume { prev_temp_target } else { None };
        execute_job(
            st,
            jid,
            req,
            resume_target,
            allow_resume,
            conns_atomic,
            rescale_notify,
            cancel_flag,
            pause_flag,
        )
        .await;
    });

    Json(json!({"ok": true, "job": job, "replaced_id": Value::Null})).into_response()
}

async fn api_retry_download(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: Option<Json<ResumeDownloadRequest>>,
) -> Response {
    restart_existing_job(&state, id, body.map(|b| b.0), false).await
}

async fn cleanup_job_partial_artifacts(
    state: &AppState,
    job_id: &str,
    temp_target: Option<&str>,
) {
    let _ = tokio::fs::remove_dir_all(state.config.temp_dir.join(job_id)).await;
    if let Some(t) = temp_target {
        if !t.is_empty() && !t.contains('/') && !t.contains('\\') && !t.contains("..") {
            let full = state.config.download_dir.join(t);
            purge_existing_aria2_target(
                &state.client,
                &state.config.aria2_rpc_url,
                &state.config.aria2_rpc_secret,
                &full,
            )
            .await;
            let _ = tokio::fs::remove_file(&full).await;
            let _ = tokio::fs::remove_file(state.config.download_dir.join(format!("{t}.aria2")))
                .await;
        }
    }
}

async fn run_mode_once(
    state: &AppState,
    chosen_mode: &DownloadMode,
    job_id: &str,
    req: &CreateDownloadRequest,
    resume_target: Option<String>,
    allow_resume: bool,
    desired_connections: Arc<AtomicUsize>,
    rescale_notify: Arc<Notify>,
    cancel_flag: &Arc<AtomicBool>,
    pause_flag: &Arc<AtomicBool>,
    update_fn: &(impl Fn(Box<dyn FnOnce(&mut DownloadJob) + Send>) + Send + Sync + Clone + 'static),
) -> Result<DownloadOutcome, String> {
    match chosen_mode {
        DownloadMode::Parallel | DownloadMode::Auto => {
            run_parallel_hls_or_fallback(
                state.client.clone(),
                state.config.download_dir.clone(),
                state.config.temp_dir.clone(),
                job_id.to_string(),
                req.url.clone(),
                req.filename.clone(),
                allow_resume,
                desired_connections,
                rescale_notify,
                req.headers.clone(),
                cancel_flag.clone(),
                pause_flag.clone(),
                update_fn.clone(),
            )
            .await
        }
        DownloadMode::Ffmpeg => {
            run_ffmpeg_direct(
                state.config.download_dir.clone(),
                state.config.temp_dir.clone(),
                job_id.to_string(),
                req.url.clone(),
                req.filename.clone(),
                req.headers.clone(),
                cancel_flag.clone(),
                pause_flag.clone(),
                update_fn.clone(),
            )
            .await
        }
        DownloadMode::Aria2 => {
            run_aria2_download(
                state.client.clone(),
                state.config.aria2_rpc_url.clone(),
                state.config.aria2_rpc_secret.clone(),
                state.config.download_dir.clone(),
                job_id.to_string(),
                req.url.clone(),
                req.filename.clone(),
                if allow_resume { resume_target } else { None },
                desired_connections,
                rescale_notify,
                req.headers.clone(),
                cancel_flag.clone(),
                pause_flag.clone(),
                update_fn.clone(),
            )
            .await
        }
    }
}

async fn execute_job(
    state: AppState,
    job_id: String,
    req: CreateDownloadRequest,
    initial_resume_target: Option<String>,
    attempt_resume: bool,
    desired_connections: Arc<AtomicUsize>,
    rescale_notify: Arc<Notify>,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
) {
    let (upd_tx, mut upd_rx) =
        mpsc::unbounded_channel::<Box<dyn FnOnce(&mut DownloadJob) + Send>>();
    let upd_handle = {
        let st = state.clone();
        let jid = job_id.clone();
        let pflag = pause_flag.clone();
        tokio::spawn(async move {
            while let Some(mutator) = upd_rx.recv().await {
                let updated = {
                    let mut jobs = st.jobs.write().await;
                    if let Some(j) = jobs.iter_mut().find(|x| x.id == jid) {
                        if matches!(
                            j.status,
                            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
                        ) {
                            None
                        } else {
                            mutator(j);
                            if pflag.load(Ordering::Relaxed)
                                && matches!(
                                    j.status,
                                    JobStatus::Downloading | JobStatus::Inspecting | JobStatus::Queued
                                )
                            {
                                j.status = JobStatus::Paused;
                                j.speed_bps = 0;
                            }
                            Some(j.clone())
                        }
                    } else {
                        None
                    }
                };
                if let Some(j) = updated {
                    broadcast_state(&st, &j);
                }
            }
        })
    };

    let update_fn = move |mutator: Box<dyn FnOnce(&mut DownloadJob) + Send>| {
        let _ = upd_tx.send(mutator);
    };

    update_fn(Box::new(|job| {
        job.status = JobStatus::Inspecting;
        job.updated_at = Utc::now().to_rfc3339();
    }));

    let chosen_mode = match &req.mode {
        DownloadMode::Auto => {
            if looks_like_hls(&req.url) {
                DownloadMode::Parallel
            } else {
                match inspect_media_url(&state.client, &req.url, &req.headers).await {
                    Ok(info) if info.kind == "master" || info.kind == "media" => {
                        DownloadMode::Parallel
                    }
                    _ => DownloadMode::Aria2,
                }
            }
        }
        other => other.clone(),
    };

    let has_local_temp = attempt_resume
        && (state.config.temp_dir.join(&job_id).exists()
            || initial_resume_target
                .as_deref()
                .map(|t| state.config.download_dir.join(format!("{t}.aria2")).exists())
                .unwrap_or(false));

    let outcome = if cancel_flag.load(Ordering::Relaxed) {
        Err("Cancelled by user".to_string())
    } else {
        run_mode_once(
            &state,
            &chosen_mode,
            &job_id,
            &req,
            initial_resume_target.clone(),
            has_local_temp,
            desired_connections,
            rescale_notify,
            &cancel_flag,
            &pause_flag,
            &update_fn,
        )
        .await
    };

    // Drain every ordered progress/status update strictly before writing final job state
    drop(update_fn);
    let _ = upd_handle.await;

    // On Ok: keep the final output file (`temp_target` for aria2) and clean only work_dir + `.aria2` sidecar.
    // On Cancel: delete all partial artifacts (`work_dir`, `temp_target`, `.aria2`).
    // On Failed: preserve everything on disk for Resume until user clicks Retry or Remove.
    if outcome.is_ok() {
        let latest_temp_target = {
            let jobs = state.jobs.read().await;
            jobs.iter()
                .find(|x| x.id == job_id)
                .and_then(|x| x.temp_target.clone())
                .or(initial_resume_target)
        };
        let _ = tokio::fs::remove_dir_all(state.config.temp_dir.join(&job_id)).await;
        if let Some(t) = latest_temp_target.as_deref() {
            if !t.is_empty() && !t.contains('/') && !t.contains('\\') && !t.contains("..") {
                let _ = tokio::fs::remove_file(state.config.download_dir.join(format!("{t}.aria2"))).await;
            }
        }
    } else if cancel_flag.load(Ordering::Relaxed) {
        let latest_temp_target = {
            let jobs = state.jobs.read().await;
            jobs.iter()
                .find(|x| x.id == job_id)
                .and_then(|x| x.temp_target.clone())
                .or(initial_resume_target)
        };
        cleanup_job_partial_artifacts(&state, &job_id, latest_temp_target.as_deref()).await;
    }

    let final_job = {
        let mut jobs = state.jobs.write().await;
        if let Some(j) = jobs.iter_mut().find(|x| x.id == job_id) {
            match outcome {
                Ok(done) => {
                    j.status = JobStatus::Completed;
                    j.progress_pct = 100.0;
                    j.output_file = Some(done.file_name);
                    j.output_size = Some(done.file_size);
                    j.crc32 = done.crc32;
                    j.sha256 = done.sha256;
                    j.verified_bytes = done.verified_bytes;
                    j.verified_streams = done.verified_streams;
                    j.temp_target = None;
                    j.speed_bps = 0;
                    j.error = None;
                }
                Err(err) => {
                    if cancel_flag.load(Ordering::Relaxed) {
                        j.status = JobStatus::Cancelled;
                        j.temp_target = None;
                        j.error = Some("Cancelled by user".to_string());
                    } else {
                        j.status = JobStatus::Failed;
                        j.error = Some(err);
                    }
                    j.speed_bps = 0;
                }
            }
            j.updated_at = Utc::now().to_rfc3339();
            Some(j.clone())
        } else {
            None
        }
    };

    state.controls.write().await.remove(&job_id);
    persist_jobs(&state).await;
    if let Some(j) = final_job {
        broadcast_state(&state, &j);
    }
    let stats = collect_stats_snapshot(&state).await;
    let _ = state
        .events_tx
        .send(json!({"type": "stats", "stats": stats}).to_string());
}

async fn api_update_connections(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<UpdateConnectionsRequest>,
) -> Response {
    let new_conns = body.connections.clamp(1, 16);
    let ctrl = state.controls.read().await.get(&id).cloned();

    let updated = {
        let mut jobs = state.jobs.write().await;
        match jobs.iter_mut().find(|j| j.id == id) {
            Some(j) if matches!(j.status, JobStatus::Completed | JobStatus::Cancelled | JobStatus::Muxing) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "Cannot adjust connections once completed, cancelled, or muxing"})),
                )
                    .into_response();
            }
            Some(j) => {
                j.connections = new_conns;
                if j.resolved_mode.starts_with("parallel") {
                    j.resolved_mode = format!("parallel ({new_conns}x)");
                } else if j.resolved_mode.starts_with("aria2") {
                    j.resolved_mode = format!("aria2 ({new_conns}x)");
                }
                j.updated_at = Utc::now().to_rfc3339();
                Some(j.clone())
            }
            None => None,
        }
    };

    let Some(job) = updated else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "Job not found"}))).into_response();
    };

    if let Some(c) = ctrl {
        c.connections.store(new_conns, Ordering::SeqCst);
        c.rescale.notify_waiters();
    }

    persist_jobs(&state).await;
    broadcast_state(&state, &job);
    Json(json!({"ok": true, "job": job})).into_response()
}

async fn api_pause_download(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let ctrl = state.controls.read().await.get(&id).cloned();
    let Some(ctrl) = ctrl else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Active job not found"})),
        )
            .into_response();
    };
    let updated = {
        let mut jobs = state.jobs.write().await;
        match jobs.iter_mut().find(|j| j.id == id) {
            Some(j) if j.status == JobStatus::Muxing => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "Cannot pause while muxing"})),
                )
                    .into_response();
            }
            Some(j) => {
                ctrl.pause.store(true, Ordering::Relaxed);
                ctrl.rescale.notify_waiters();
                j.status = JobStatus::Paused;
                j.speed_bps = 0;
                j.updated_at = Utc::now().to_rfc3339();
                Some(j.clone())
            }
            None => None,
        }
    };
    if let Some(j) = updated {
        persist_jobs(&state).await;
        broadcast_state(&state, &j);
        return Json(json!({"ok": true, "job": j})).into_response();
    }
    (StatusCode::NOT_FOUND, Json(json!({"error": "Job not found"}))).into_response()
}

async fn api_resume_download(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: Option<Json<ResumeDownloadRequest>>,
) -> Response {
    let ctrl = state.controls.read().await.get(&id).cloned();
    let Some(ctrl) = ctrl else {
        return restart_existing_job(&state, id, body.map(|b| b.0), true).await;
    };
    ctrl.pause.store(false, Ordering::Relaxed);
    ctrl.rescale.notify_waiters();
    let updated = {
        let mut jobs = state.jobs.write().await;
        if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
            if j.status == JobStatus::Paused {
                j.status = JobStatus::Downloading;
            }
            j.updated_at = Utc::now().to_rfc3339();
            Some(j.clone())
        } else {
            None
        }
    };
    if let Some(j) = updated {
        persist_jobs(&state).await;
        broadcast_state(&state, &j);
        return Json(json!({"ok": true, "job": j})).into_response();
    }
    (StatusCode::NOT_FOUND, Json(json!({"error": "Job not found"}))).into_response()
}

async fn api_cancel_download(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Some(ctrl) = state.controls.read().await.get(&id) {
        ctrl.cancel.store(true, Ordering::Relaxed);
        ctrl.pause.store(false, Ordering::Relaxed);
        ctrl.rescale.notify_waiters();
        return Json(json!({"ok": true})).into_response();
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "Active job not found"})),
    )
        .into_response()
}

async fn api_delete_download(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DeleteJobQuery>,
) -> Response {
    if let Some(ctrl) = state.controls.read().await.get(&id) {
        ctrl.cancel.store(true, Ordering::Relaxed);
        ctrl.pause.store(false, Ordering::Relaxed);
        ctrl.rescale.notify_waiters();
    }
    let removed = {
        let mut jobs = state.jobs.write().await;
        if let Some(pos) = jobs.iter().position(|j| j.id == id) {
            Some(jobs.remove(pos))
        } else {
            None
        }
    };
    if let Some(job) = removed {
        cleanup_job_partial_artifacts(&state, &id, job.temp_target.as_deref()).await;
        let mut file_deleted = false;
        if q.delete_file.unwrap_or(false) {
            if let Some(fname) = job.output_file {
                if !fname.contains('/') && !fname.contains('\\') && !fname.contains("..") {
                    if tokio::fs::remove_file(state.config.download_dir.join(fname))
                        .await
                        .is_ok()
                    {
                        file_deleted = true;
                    }
                }
            }
        }
        persist_jobs(&state).await;
        let _ = state
            .events_tx
            .send(json!({"type": "deleted", "id": id, "file_deleted": file_deleted}).to_string());
        let stats = collect_stats_snapshot(&state).await;
        let _ = state
            .events_tx
            .send(json!({"type": "stats", "stats": stats}).to_string());
        return Json(json!({"ok": true, "file_deleted": file_deleted})).into_response();
    }
    (StatusCode::NOT_FOUND, Json(json!({"error": "Job not found"}))).into_response()
}

async fn api_delete_file(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid filename"})),
        )
            .into_response();
    }
    let path: PathBuf = state.config.download_dir.join(&name);
    match tokio::fs::metadata(&path).await {
        Ok(m) if m.is_file() => {}
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "File not found"})),
            )
                .into_response()
        }
    }
    if let Err(e) = tokio::fs::remove_file(&path).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Delete failed: {e}")})),
        )
            .into_response();
    }

    let mut updated_jobs = Vec::new();
    {
        let mut jobs = state.jobs.write().await;
        let now = Utc::now().to_rfc3339();
        for j in jobs.iter_mut() {
            if j.output_file.as_deref() == Some(name.as_str()) {
                j.output_file = None;
                j.output_size = None;
                j.updated_at = now.clone();
                updated_jobs.push(j.clone());
            }
        }
    }
    if !updated_jobs.is_empty() {
        persist_jobs(&state).await;
        for j in updated_jobs {
            broadcast_state(&state, &j);
        }
    }
    let _ = state
        .events_tx
        .send(json!({"type": "files_changed"}).to_string());
    Json(json!({"ok": true, "deleted_file": name})).into_response()
}

async fn api_sse_events(
    _user: AuthUser,
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events_tx.subscribe();
    let stream = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(msg) => {
                    return Some((Ok(Event::default().data(msg)), rx));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn api_serve_file(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<FileDownloadQuery>,
    headers: HeaderMap,
) -> Response {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return (StatusCode::BAD_REQUEST, "Invalid filename").into_response();
    }
    let path: PathBuf = state.config.download_dir.join(&name);
    let mut file = match File::open(&path).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "File not found").into_response(),
    };
    let meta = match file.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return (StatusCode::NOT_FOUND, "File not found").into_response(),
    };
    let total = meta.len();
    let content_type = if name.to_ascii_lowercase().ends_with(".mp4") {
        "video/mp4"
    } else if name.to_ascii_lowercase().ends_with(".mkv") {
        "video/x-matroska"
    } else if name.to_ascii_lowercase().ends_with(".webm") {
        "video/webm"
    } else {
        "application/octet-stream"
    };

    let disp = if q.dl == Some(1) {
        format!("attachment; filename=\"{}\"", name.replace('"', "_"))
    } else {
        format!("inline; filename=\"{}\"", name.replace('"', "_"))
    };

    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = range_hdr.strip_prefix("bytes=") {
            if let Some((s_str, e_str)) = spec.split_once('-') {
                let start = s_str.trim().parse::<u64>().unwrap_or(0);
                let end = e_str
                    .trim()
                    .parse::<u64>()
                    .unwrap_or_else(|_| total.saturating_sub(1))
                    .min(total.saturating_sub(1));
                if start <= end && start < total {
                    let len = end - start + 1;
                    if file.seek(SeekFrom::Start(start)).await.is_ok() {
                        let limited = file.take(len);
                        let stream = ReaderStream::new(limited);
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_TYPE, content_type)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_LENGTH, len.to_string())
                            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                            .header(header::CONTENT_DISPOSITION, disp)
                            .body(axum::body::Body::from_stream(stream))
                            .unwrap();
                    }
                }
            }
        }
    }

    let stream = ReaderStream::new(file);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, total.to_string())
        .header(header::CONTENT_DISPOSITION, disp)
        .body(axum::body::Body::from_stream(stream))
        .unwrap()
}
