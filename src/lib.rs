pub mod aria2;
pub mod auth;
pub mod ext;
pub mod fs_ops;
pub mod hls;
pub mod models;
pub mod ssrf;
pub mod thumbnails;

use crate::aria2::{
    aria2_add_encoded_file, aria2_add_uris, aria2_control, aria2_get_files,
    aria2_get_global_options, aria2_get_peers, aria2_get_task_options, aria2_set_global_options,
    aria2_set_task_options, aria2_snapshot, forward_jsonrpc_raw, purge_existing_aria2_target,
    run_aria2_download, unique_filename, Aria2TaskOptions,
};
use crate::auth::{
    AuthManager, AuthUser, HasAuth, FILE_LINK_TTL_SECS, SESSION_COOKIE_NAME, SESSION_TTL_SECS,
};
use crate::ext::{DownloadExtension, ExtHost, ExtJobContext, JobUpdater};
use crate::fs_ops::{
    detect_mime_type, list_directory, render_ariang_html, resolve_safe_rel_path,
    validate_single_entry_name,
};
use crate::hls::{inspect_media_url, looks_like_hls, run_ffmpeg_direct, run_parallel_hls_or_fallback};
pub use crate::models::AppConfig;
use crate::models::{
    CreateDownloadRequest, DownloadJob, DownloadMode, DownloadOutcome, InspectRequest,
    InspectResponse, JobStatus, ResumeDownloadRequest, UpdateConnectionsRequest,
};
use crate::ssrf::{
    derive_name_from_url, is_generic_placeholder_name, is_magnet_uri, is_metalink_url,
    is_torrent_url, magnet_display_name, validate_public_url,
};
use base64::{engine::general_purpose::STANDARD as B64STD, Engine as _};
use crate::thumbnails::{
    is_valid_thumb_asset, is_valid_thumb_key, is_video_rel_path, ThumbnailManager,
    SPRITE_FILENAME, VTT_FILENAME,
};
use axum::{
    extract::{DefaultBodyLimit, OriginalUri, Path as AxumPath, Query, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Redirect, Response,
    },
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Utc;
use futures::{
    stream::{self, Stream},
    TryStreamExt,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    path::Path,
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
use tokio_util::io::{ReaderStream, StreamReader};

const LOGIN_HTML: &str = include_str!("../static/login.html");
const INDEX_HTML: &str = include_str!("../static/index.html");
const DEFAULT_USERSCRIPT_JS: &str = include_str!("../userscript/nesthub-hls.user.js");

const CHROME_EXT_FILES: &[(&str, &[u8])] = &[
    ("nesthub-chrome/manifest.json", include_bytes!("../chrome-extension/manifest.json")),
    ("nesthub-chrome/shared.js", include_bytes!("../chrome-extension/shared.js")),
    ("nesthub-chrome/page_hook.js", include_bytes!("../chrome-extension/page_hook.js")),
    ("nesthub-chrome/content.js", include_bytes!("../chrome-extension/content.js")),
    ("nesthub-chrome/background.js", include_bytes!("../chrome-extension/background.js")),
    ("nesthub-chrome/popup.html", include_bytes!("../chrome-extension/popup.html")),
    ("nesthub-chrome/popup.css", include_bytes!("../chrome-extension/popup.css")),
    ("nesthub-chrome/popup.js", include_bytes!("../chrome-extension/popup.js")),
    ("nesthub-chrome/options.html", include_bytes!("../chrome-extension/options.html")),
    ("nesthub-chrome/options.js", include_bytes!("../chrome-extension/options.js")),
    ("nesthub-chrome/README.md", include_bytes!("../chrome-extension/README.md")),
    ("nesthub-chrome/icons/icon16.png", include_bytes!("../chrome-extension/icons/icon16.png")),
    ("nesthub-chrome/icons/icon32.png", include_bytes!("../chrome-extension/icons/icon32.png")),
    ("nesthub-chrome/icons/icon48.png", include_bytes!("../chrome-extension/icons/icon48.png")),
    ("nesthub-chrome/icons/icon128.png", include_bytes!("../chrome-extension/icons/icon128.png")),
];

static NEXT_JOB_SEQ: AtomicU64 = AtomicU64::new(1);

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
pub struct AppState {
    pub config: AppConfig,
    pub auth: Arc<AuthManager>,
    thumbs: ThumbnailManager,
    client: Client,
    pub jobs: Arc<RwLock<Vec<DownloadJob>>>,
    controls: Arc<RwLock<HashMap<String, JobControl>>>,
    history: Arc<Mutex<VecDeque<TelemetrySample>>>,
    peak_speed_bps: Arc<AtomicU64>,
    pub events_tx: broadcast::Sender<String>,
    extensions: Arc<Vec<Arc<dyn DownloadExtension>>>,
}

impl AppState {
    pub fn ext_host(&self) -> ExtHost {
        ExtHost {
            download_dir: self.config.download_dir.clone(),
            temp_dir: self.config.temp_dir.clone(),
            data_dir: self.config.data_dir.clone(),
            auth: self.auth.clone(),
            events_tx: self.events_tx.clone(),
            http_client: self.client.clone(),
        }
    }

    fn find_ext(&self, id: &str) -> Option<Arc<dyn DownloadExtension>> {
        self.extensions.iter().find(|e| e.id() == id).cloned()
    }

    fn ext_for_mode(&self, mode: &DownloadMode) -> Option<Arc<dyn DownloadExtension>> {
        mode.extension_id().and_then(|id| self.find_ext(id))
    }

    fn ext_for_auto(&self, url: &str, req_ext: Option<&Value>, extra: &HashMap<String, Value>) -> Option<Arc<dyn DownloadExtension>> {
        for ext in self.extensions.iter() {
            let opts = req_ext.or_else(|| extra.get(ext.id()));
            if ext.matches_input(url, opts) {
                return Some(ext.clone());
            }
        }
        None
    }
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
    exp: Option<i64>,
    sig: Option<String>,
}

#[derive(Deserialize)]
struct DeleteJobQuery {
    delete_file: Option<bool>,
}

#[derive(Deserialize, Default)]
struct LoginPageQuery {
    next: Option<String>,
}

#[derive(Deserialize, Default)]
struct FsPathQuery {
    path: Option<String>,
}

#[derive(Deserialize)]
struct FsMkdirBody {
    path: Option<String>,
    name: String,
}

#[derive(Deserialize)]
struct FsRenameBody {
    path: String,
    new_name: Option<String>,
    dest_dir: Option<String>,
}

#[derive(Deserialize)]
struct FsUploadQuery {
    path: Option<String>,
    filename: String,
}

#[derive(Deserialize)]
struct Aria2AddBody {
    urls: Vec<String>,
    filename: Option<String>,
    dir: Option<String>,
    connections: Option<usize>,
    headers: Option<HashMap<String, String>>,
    #[serde(default)]
    separate_tasks: Option<bool>,
    #[serde(flatten, default)]
    options: Aria2TaskOptions,
}

#[derive(Deserialize)]
struct Aria2TorrentUploadBody {
    #[serde(default)]
    kind: Option<String>,
    data_base64: String,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(flatten, default)]
    options: Aria2TaskOptions,
}

#[derive(Deserialize)]
struct Aria2TorrentFromFileBody {
    path: String,
    #[serde(default)]
    dir: Option<String>,
    #[serde(flatten, default)]
    options: Aria2TaskOptions,
}

#[derive(Deserialize)]
struct Aria2ActionBody {
    gid: Option<String>,
    action: String,
}

pub async fn run_server(config: AppConfig, extensions: Vec<Arc<dyn DownloadExtension>>) {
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

    let state = init_app_state(config.clone(), force_setup, extensions).await;
    let operator_name = state.auth.username().to_string();
    let app = build_router(state);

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

pub async fn init_app_state(
    config: AppConfig,
    force_setup: bool,
    extensions: Vec<Arc<dyn DownloadExtension>>,
) -> AppState {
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
        .pool_max_idle_per_host(32)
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
    let thumbs = ThumbnailManager::new(&config.data_dir, &config.download_dir);
    {
        let t_prune = thumbs.clone();
        tokio::spawn(async move {
            t_prune.prune_orphans().await;
        });
    }
    let state = AppState {
        config,
        auth,
        thumbs,
        client,
        jobs: Arc::new(RwLock::new(loaded_jobs)),
        controls: Arc::new(RwLock::new(HashMap::new())),
        history: Arc::new(Mutex::new(initial_hist)),
        peak_speed_bps: Arc::new(AtomicU64::new(0)),
        events_tx,
        extensions: Arc::new(extensions),
    };
    let host = state.ext_host();
    for ext in state.extensions.iter() {
        if let Err(e) = ext.init(host.clone()).await {
            eprintln!("nesthub: extension `{}` init failed: {e}", ext.id());
        }
    }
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

    state
}

async fn require_ext_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if has_valid_session_auth(req.headers(), &state.auth) {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response()
    }
}

async fn api_list_extensions(
    _user: AuthUser,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let items: Vec<_> = state.extensions.iter().map(|e| e.manifest()).collect();
    Json(json!({ "ok": true, "extensions": items }))
}

async fn api_ext_asset(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath((ext_id, asset)): AxumPath<(String, String)>,
) -> Response {
    let Some(ext) = state.find_ext(&ext_id) else {
        return (StatusCode::NOT_FOUND, "Extension not found").into_response();
    };
    let Some(bundle) = ext.ui_bundle() else {
        return (StatusCode::NOT_FOUND, "Extension has no UI assets").into_response();
    };
    let (body, content_type) = match asset.as_str() {
        "style.css" => (bundle.css, "text/css; charset=utf-8"),
        "view.html" => (bundle.view_html, "text/html; charset=utf-8"),
        "app.js" => (bundle.app_js, "application/javascript; charset=utf-8"),
        _ => (None, "text/plain; charset=utf-8"),
    };
    match body {
        Some(text) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type),
                (header::CACHE_CONTROL, "no-store"),
            ],
            text,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "Asset not found").into_response(),
    }
}

pub fn build_router(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/", get(serve_dashboard))
        .route("/files", get(|| async { Redirect::permanent("/files/") }))
        .route("/files/", get(serve_dashboard))
        .route("/files/{*rest}", get(serve_dashboard))
        .route("/ariang", get(|| async { Redirect::permanent("/ariang/") }))
        .route("/ariang/", get(serve_dashboard))
        .route("/extensions", get(|| async { Redirect::permanent("/extensions/") }))
        .route("/extensions/", get(serve_dashboard))
        .route("/downloader", get(|| async { Redirect::permanent("/downloader/") }))
        .route("/downloader/", get(serve_downloader))
        .route("/login", get(serve_login))
        .route("/api/login", post(api_login))
        .route("/api/logout", post(api_logout))
        .route("/api/auth/me", get(api_auth_me))
        .route("/api/auth/token", get(api_auth_token))
        .route("/api/extensions", get(api_list_extensions))
        .route("/ext/{id}/{asset}", get(api_ext_asset))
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
        .route("/api/fs", get(api_fs_list).delete(api_fs_delete))
        .route("/api/fs/mkdir", post(api_fs_mkdir))
        .route("/api/fs/rename", post(api_fs_rename))
        .route(
            "/api/fs/upload",
            post(api_fs_upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/aria2/status", get(api_aria2_status))
        .route("/api/aria2/add", post(api_aria2_add))
        .route(
            "/api/aria2/torrent",
            post(api_aria2_add_torrent).layer(DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .route("/api/aria2/torrent-from-file", post(api_aria2_torrent_from_file))
        .route("/api/aria2/action", post(api_aria2_action))
        .route("/api/aria2/tasks/{gid}/files", get(api_aria2_task_files))
        .route("/api/aria2/tasks/{gid}/peers", get(api_aria2_task_peers))
        .route(
            "/api/aria2/tasks/{gid}/options",
            get(api_aria2_get_task_options).post(api_aria2_set_task_options),
        )
        .route(
            "/api/aria2/options",
            get(api_aria2_get_global_options).post(api_aria2_set_global_options),
        )
        .route(
            "/api/aria2/rpc",
            post(api_aria2_jsonrpc).layer(DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .route(
            "/jsonrpc",
            post(api_aria2_jsonrpc).layer(DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .route("/api/files/{*name}", get(api_serve_file).delete(api_delete_file))
        .route("/api/thumbs/{*path}", get(api_thumbs_status))
        .route("/api/thumb-asset/{key}/{asset}", get(api_serve_thumb_asset))
        .route("/api/userscript", get(api_serve_userscript))
        .route("/api/extension/chrome.zip", get(api_serve_chrome_extension))
        .route("/api/extension/chrome", get(api_serve_chrome_extension))
        .route("/api/vpn/status", get(api_vpn_status))
        .route("/api/vpn/config", get(api_vpn_config))
        .route("/api/vpn/qr", get(api_vpn_qr))
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .with_state(state.clone());

    let host = state.ext_host();
    for ext in state.extensions.iter() {
        let route_path = ext.route_path().trim_end_matches('/');
        if !route_path.is_empty() && route_path.starts_with('/') {
            let with_slash = format!("{route_path}/");
            let redirect_target = with_slash.clone();
            app = app.merge(
                Router::new()
                    .route(
                        route_path,
                        get(move || {
                            let target = redirect_target.clone();
                            async move { Redirect::permanent(&target) }
                        }),
                    )
                    .route(&with_slash, get(serve_dashboard))
                    .with_state(state.clone()),
            );
        }
        let ext_routes = ext.routes(host.clone()).layer(middleware::from_fn_with_state(
            state.clone(),
            require_ext_auth,
        ));
        app = app.merge(ext_routes);
    }

    app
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

fn has_valid_session_auth(headers: &HeaderMap, auth: &AuthManager) -> bool {
    if let Some(auth_val) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = auth_val
            .strip_prefix("Bearer ")
            .or_else(|| auth_val.strip_prefix("bearer "))
        {
            let trimmed = bearer.trim();
            if !trimmed.is_empty() && auth.verify_token(trimmed).is_some() {
                return true;
            }
        }
    }
    has_valid_session_cookie(headers, auth)
}

fn has_valid_session_cookie(headers: &HeaderMap, auth: &AuthManager) -> bool {
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == SESSION_COOKIE_NAME && auth.verify_token(v.trim()).is_some() {
                    return true;
                }
            }
        }
    }
    false
}

fn redirect_to_login_with_next(uri: &OriginalUri) -> Response {
    let target = uri.0.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    if target.is_empty() || target == "/" {
        return Redirect::to("/login").into_response();
    }
    Redirect::to(&format!("/login?next={}", rfc5987_encode(target))).into_response()
}

async fn serve_login(
    headers: HeaderMap,
    Query(q): Query<LoginPageQuery>,
    State(state): State<AppState>,
) -> Response {
    if has_valid_session_cookie(&headers, &state.auth) {
        let next = q
            .next
            .as_deref()
            .filter(|s| s.starts_with('/') && !s.starts_with("//"))
            .unwrap_or("/");
        return Redirect::to(next).into_response();
    }
    Html(LOGIN_HTML).into_response()
}

async fn serve_dashboard(
    headers: HeaderMap,
    uri: OriginalUri,
    State(state): State<AppState>,
) -> Response {
    if !has_valid_session_cookie(&headers, &state.auth) {
        return redirect_to_login_with_next(&uri);
    }
    Html(INDEX_HTML).into_response()
}

async fn serve_downloader(
    headers: HeaderMap,
    uri: OriginalUri,
    State(state): State<AppState>,
) -> Response {
    if !has_valid_session_cookie(&headers, &state.auth) {
        return redirect_to_login_with_next(&uri);
    }
    let candidate_paths = [
        std::env::var("ARIANG_HTML_PATH").ok(),
        Some("/var/www/ariang/index.html".to_string()),
        Some("/var/www/downloader/index.html".to_string()),
    ];
    for maybe_path in candidate_paths.into_iter().flatten() {
        if let Ok(raw_html) = tokio::fs::read_to_string(&maybe_path).await {
            let proto = headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("http");
            let host_hdr = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("localhost");
            let (host_only, explicit_port) = match host_hdr.rsplit_once(':') {
                Some((h, p)) if !h.contains(']') && p.chars().all(|c| c.is_ascii_digit()) => {
                    (h, Some(p))
                }
                _ => (host_hdr, None),
            };
            let port = explicit_port.unwrap_or_else(|| {
                if proto.eq_ignore_ascii_case("https") {
                    "443"
                } else {
                    "80"
                }
            });
            return Html(render_ariang_html(&raw_html, proto, host_only, port)).into_response();
        }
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

async fn api_serve_userscript(_user: AuthUser, headers: HeaderMap) -> Response {
    let override_path = std::env::var("NESTHUB_USERSCRIPT_PATH")
        .or_else(|_| std::env::var("HLS_USERSCRIPT_PATH"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let local = Path::new("userscript/nesthub-hls.user.js");
            local.exists().then(|| local.to_string_lossy().into_owned())
        });

    let mut js = match override_path {
        Some(p) => tokio::fs::read_to_string(&p)
            .await
            .unwrap_or_else(|_| DEFAULT_USERSCRIPT_JS.to_string()),
        None => DEFAULT_USERSCRIPT_JS.to_string(),
    };

    if let Some(host_raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let host_clean: String = host_raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
            .collect();
        if !host_clean.is_empty() {
            let proto = headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .filter(|p| p.eq_ignore_ascii_case("https") || p.eq_ignore_ascii_case("http"))
                .map(|p| p.to_ascii_lowercase())
                .unwrap_or_else(|| "http".to_string());
            let host_only = match host_clean.rsplit_once(':') {
                Some((h, p)) if !h.contains(']') && p.chars().all(|c| c.is_ascii_digit()) => h,
                _ => host_clean.as_str(),
            };
            let dynamic_origin = format!("{proto}://{host_clean}");
            js = js
                .replace(
                    "const DEFAULT_SERVER_ORIGIN = \"http://127.0.0.1:8090\";",
                    &format!("const DEFAULT_SERVER_ORIGIN = \"{dynamic_origin}\";"),
                )
                .replace(
                    "// @namespace    http://127.0.0.1:8090/",
                    &format!("// @namespace    {dynamic_origin}/"),
                );
            if host_only != "127.0.0.1" && host_only != "localhost" {
                js = js.replace(
                    "// @connect      localhost",
                    &format!("// @connect      localhost\n// @connect      {host_only}"),
                );
            }
        }
    }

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

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let len = data.len() as u32;
        let offset = out.len() as u32;

        // Local file header (method 0 = stored, UTF-8 flag bit 11 = 0x0800)
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn origin_from_headers(headers: &HeaderMap) -> String {
    if let Some(host_raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let host_clean: String = host_raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
            .collect();
        if !host_clean.is_empty() {
            let proto = headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .filter(|p| p.eq_ignore_ascii_case("https") || p.eq_ignore_ascii_case("http"))
                .map(|p| p.to_ascii_lowercase())
                .unwrap_or_else(|| "http".to_string());
            return format!("{proto}://{host_clean}");
        }
    }
    "http://127.0.0.1:8090".to_string()
}

async fn api_serve_chrome_extension(_user: AuthUser, headers: HeaderMap) -> Response {
    let dynamic_origin = origin_from_headers(&headers);
    let cfg_bytes = serde_json::to_vec_pretty(&json!({ "default_origin": dynamic_origin }))
        .unwrap_or_else(|_| br#"{"default_origin":"http://127.0.0.1:8090"}"#.to_vec());

    let mut owned_overrides: Vec<(String, Vec<u8>)> = Vec::new();
    for (zip_name, embedded) in CHROME_EXT_FILES {
        let rel = zip_name.strip_prefix("nesthub-chrome/").unwrap_or(zip_name);
        let disk_path = Path::new("chrome-extension").join(rel);
        let bytes = match tokio::fs::read(&disk_path).await {
            Ok(b) => b,
            Err(_) => embedded.to_vec(),
        };
        owned_overrides.push(((*zip_name).to_string(), bytes));
    }
    owned_overrides.push(("nesthub-chrome/server_config.json".to_string(), cfg_bytes));

    let entry_refs: Vec<(&str, &[u8])> = owned_overrides
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let zip_bytes = build_stored_zip(&entry_refs);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"nesthub-chrome-extension.zip\"",
        )
        .body(axum::body::Body::from(zip_bytes))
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
    let trimmed = body.url.trim();
    if is_magnet_uri(trimmed) || is_torrent_url(trimmed) || is_metalink_url(trimmed) {
        let is_ml = is_metalink_url(trimmed);
        let suggested = if is_magnet_uri(trimmed) {
            magnet_display_name(trimmed)
        } else {
            derive_name_from_url(trimmed)
        };
        return Json(InspectResponse {
            kind: if is_ml { "metalink" } else { "torrent" }.to_string(),
            variants: Vec::new(),
            segment_count: None,
            duration_secs: None,
            estimated_bytes: None,
            encrypted: false,
            is_live: false,
            content_format: Some(if is_magnet_uri(trimmed) {
                "magnet".to_string()
            } else if is_ml {
                "metalink".to_string()
            } else {
                "torrent".to_string()
            }),
            health_status: Some("healthy".to_string()),
            health_note: Some("Handled automatically by Aria2 BitTorrent/Metalink engine".to_string()),
            segments_probed: None,
            segments_healthy: None,
            segments_broken: None,
            suggested_name: suggested,
        })
        .into_response();
    }
    match inspect_media_url(&state.client, trimmed, &body.headers).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

// ---------------------------------------------------------------------------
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
    let mut disk_dirs = Vec::new();
    let mut file_sigs: HashMap<String, Value> = HashMap::new();
    for j in &jobs {
        if let Some(ref out_file) = j.output_file {
            if !out_file.is_empty() && !file_sigs.contains_key(out_file) {
                let (exp, sig) = state.auth.sign_file_link(out_file, FILE_LINK_TTL_SECS);
                file_sigs.insert(out_file.clone(), json!({ "exp": exp, "sig": sig }));
            }
        }
    }
    if let Ok(mut entries) = tokio::fs::read_dir(&state.config.download_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if let Ok(meta) = entry.metadata().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if meta.is_dir() {
                    disk_dirs.push(name);
                } else if meta.is_file() {
                    let modified = meta
                        .modified()
                        .ok()
                        .map(|t| chrono::DateTime::<Utc>::from(t).to_rfc3339())
                        .unwrap_or_default();
                    let (exp, sig) = state.auth.sign_file_link(&name, FILE_LINK_TTL_SECS);
                    file_sigs.insert(name.clone(), json!({ "exp": exp, "sig": sig }));
                    disk_files.push(json!({
                        "name": name,
                        "size": meta.len(),
                        "modified_at": modified,
                        "exp": exp,
                        "sig": sig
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
    Json(json!({"jobs": jobs, "files": disk_files, "dirs": disk_dirs, "file_sigs": file_sigs, "stats": stats}))
}

async fn enqueue_download_job(state: &AppState, mut body: CreateDownloadRequest) -> Result<DownloadJob, String> {
    if matches!(body.mode, DownloadMode::Auto) {
        if let Some(ext) = state.ext_for_auto(&body.url, body.ext.as_ref(), &body.extra) {
            body.mode = DownloadMode::Extension(ext.id().to_string());
        } else if is_magnet_uri(&body.url) || is_torrent_url(&body.url) || is_metalink_url(&body.url) {
            body.mode = DownloadMode::Aria2;
        }
    }

    let host = state.ext_host();
    let (ext_handler, ext_meta, default_conns_override) = if let Some(ext_id) = body.mode.extension_id().map(ToString::to_string) {
        let Some(ext) = state.find_ext(&ext_id) else {
            return Err(format!("Extension `{ext_id}` is not installed"));
        };
        let raw_opts = body
            .ext
            .clone()
            .or_else(|| body.extra.get(ext.id()).cloned())
            .unwrap_or(Value::Null);
        let plan = ext.prepare_job(&host, &body.url, &raw_opts).await?;
        body.url = plan.canonical_url;
        body.ext = Some(plan.ext_opts);
        (Some(ext), plan.ext_meta, plan.default_connections)
    } else if is_magnet_uri(&body.url) {
        if !matches!(body.mode, DownloadMode::Aria2) {
            return Err("Magnet URIs require the Aria2 engine".to_string());
        }
        (None, None, None)
    } else {
        validate_public_url(&body.url).await?;
        (None, None, None)
    };

    let max_conns = ext_handler.as_ref().map(|e| e.max_connections()).unwrap_or(32);
    let default_conns = default_conns_override.unwrap_or(8).clamp(1, max_conns);
    let connections = body.connections.unwrap_or(default_conns).clamp(1, max_conns);
    let now = Utc::now().to_rfc3339();
    let seq = NEXT_JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("job_{}_{}", Utc::now().timestamp_millis(), seq);

    let requested_name = body
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let url_derived_name = if is_magnet_uri(&body.url) {
        magnet_display_name(&body.url)
    } else {
        derive_name_from_url(&body.url)
    };
    let title = match requested_name {
        Some(ref name) if !is_generic_placeholder_name(name) => name.clone(),
        other => url_derived_name
            .or(other)
            .unwrap_or_else(|| {
                if is_magnet_uri(&body.url) {
                    "Magnet Torrent".to_string()
                } else {
                    "video".to_string()
                }
            }),
    };

    let job = DownloadJob {
        id: id.clone(),
        url: body.url.clone(),
        title: title.clone(),
        filename: title.clone(),
        mode: body.mode.clone(),
        resolved_mode: body.mode.as_str().to_string(),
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
        ext_meta,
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
    let mut next_ext_patch: Option<Value> = None;

    let current_job = {
        let jobs = state.jobs.read().await;
        jobs.iter().find(|j| j.id == id).cloned()
    };
    let Some(snapshot_job) = current_job else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "Job not found"}))).into_response();
    };

    let host = state.ext_host();
    if let Some(ref p) = patch {
        if let Some(ref u) = p.url {
            let trimmed = u.trim();
            if !trimmed.is_empty() {
                next_url_override = Some(trimmed.to_string());
            }
        }
        if let Some(ref h) = p.headers {
            next_headers_override = Some(h.clone());
        }
        next_ext_patch = p.ext.clone().or_else(|| {
            snapshot_job
                .mode
                .extension_id()
                .and_then(|eid| p.extra.get(eid).cloned())
                .or_else(|| {
                    state
                        .extensions
                        .iter()
                        .find_map(|ext| p.extra.get(ext.id()).cloned())
                })
        });
    }

    let ext_handler = state.ext_for_mode(&snapshot_job.mode).or_else(|| {
        if matches!(snapshot_job.mode, DownloadMode::Auto) {
            let url_ref = next_url_override.as_deref().unwrap_or(&snapshot_job.url);
            state.ext_for_auto(
                url_ref,
                next_ext_patch.as_ref(),
                &HashMap::new(),
            )
        } else {
            None
        }
    });

    let resume_plan = if let Some(ref ext) = ext_handler {
        match ext
            .prepare_resume(
                &host,
                &snapshot_job,
                next_url_override.as_deref(),
                next_ext_patch.as_ref(),
                allow_resume,
            )
            .await
        {
            Ok(plan) => Some(plan),
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        }
    } else {
        if let Some(ref trimmed) = next_url_override {
            if is_magnet_uri(trimmed) {
                if !matches!(snapshot_job.mode, DownloadMode::Aria2 | DownloadMode::Auto) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": "Magnet URIs require the Aria2 engine"})),
                    )
                        .into_response();
                }
            } else if let Err(e) = validate_public_url(trimmed).await {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        }
        None
    };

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
        if let Some(plan_url) = resume_plan.as_ref().and_then(|p| p.canonical_url.clone()) {
            j.url = plan_url;
        } else if let Some(u) = next_url_override {
            j.url = u;
        }
        if let Some(h) = next_headers_override {
            j.headers = h;
        }
        if let Some(meta) = resume_plan.as_ref().and_then(|p| p.ext_meta.clone()) {
            j.ext_meta = Some(meta);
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
        let max_conns = ext_handler.as_ref().map(|e| e.max_connections()).unwrap_or(32);
        let connections = j.connections.clamp(1, max_conns);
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

    let max_conns = ext_handler.as_ref().map(|e| e.max_connections()).unwrap_or(32);
    let connections = job.connections.clamp(1, max_conns);
    let req_ext = resume_plan.and_then(|p| p.ext_opts).or(next_ext_patch);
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
        ext: req_ext,
        extra: HashMap::new(),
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
        DownloadMode::Extension(ext_id) => {
            let Some(ext) = state.find_ext(ext_id) else {
                return Err(format!("Extension `{ext_id}` is not installed"));
            };
            let ext_opts = req
                .ext
                .clone()
                .or_else(|| req.extra.get(ext.id()).cloned())
                .unwrap_or(Value::Null);
            let updater_cb = update_fn.clone();
            let updater: JobUpdater = Arc::new(move |m| updater_cb(m));
            let ctx = ExtJobContext {
                host: state.ext_host(),
                job_id: job_id.to_string(),
                url: req.url.clone(),
                filename: req.filename.clone(),
                resume_target: if allow_resume { resume_target } else { None },
                allow_resume,
                desired_connections,
                rescale_notify,
                cancel_flag: cancel_flag.clone(),
                pause_flag: pause_flag.clone(),
                update: updater,
            };
            ext.run_job(ctx, ext_opts).await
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
            if let Some(ext) = state.ext_for_auto(&req.url, req.ext.as_ref(), &req.extra) {
                DownloadMode::Extension(ext.id().to_string())
            } else if is_magnet_uri(&req.url) || is_torrent_url(&req.url) || is_metalink_url(&req.url) {
                DownloadMode::Aria2
            } else if looks_like_hls(&req.url) {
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
                    state.thumbs.spawn_ensure(done.file_name.clone());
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
    let ctrl = state.controls.read().await.get(&id).cloned();

    let (new_conns, updated) = {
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
                let max_conns = state
                    .ext_for_mode(&j.mode)
                    .or_else(|| {
                        let prefix = j.resolved_mode.split_whitespace().next().unwrap_or("");
                        state.find_ext(prefix)
                    })
                    .map(|e| e.max_connections())
                    .unwrap_or(32);
                let clamped = body.connections.clamp(1, max_conns);
                j.connections = clamped;
                if j.resolved_mode.starts_with("parallel") {
                    j.resolved_mode = format!("parallel ({clamped}x)");
                } else if j.resolved_mode.starts_with("aria2") {
                    j.resolved_mode = format!("aria2 ({clamped}x)");
                } else if let Some(ext_id) = j.mode.extension_id() {
                    if j.resolved_mode.starts_with(ext_id) {
                        j.resolved_mode = format!("{ext_id} ({clamped}x)");
                    }
                }
                j.updated_at = Utc::now().to_rfc3339();
                (clamped, Some(j.clone()))
            }
            None => (body.connections.clamp(1, 32), None),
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
                if let Ok((abs, clean)) = resolve_safe_rel_path(&state.config.download_dir, &fname, true) {
                    if !clean.is_empty() {
                        let is_dir = tokio::fs::metadata(&abs).await.is_ok_and(|m| m.is_dir());
                        let rm_res = if is_dir {
                            tokio::fs::remove_dir_all(&abs).await
                        } else {
                            tokio::fs::remove_file(&abs).await
                        };
                        if rm_res.is_ok() {
                            file_deleted = true;
                        }
                        if is_dir {
                            state.thumbs.cleanup_for_prefix(&clean).await;
                        } else {
                            state.thumbs.cleanup_for_rel(&clean).await;
                        }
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

async fn sync_jobs_after_fs_change(state: &AppState, old_rel: &str, new_rel: Option<String>) {
    let mut updated_jobs = Vec::new();
    {
        let mut jobs = state.jobs.write().await;
        let now = Utc::now().to_rfc3339();
        for j in jobs.iter_mut() {
            let matches_exact = j.output_file.as_deref() == Some(old_rel);
            let matches_prefix = j
                .output_file
                .as_deref()
                .is_some_and(|of| !old_rel.is_empty() && of.starts_with(&format!("{old_rel}/")));
            if matches_exact || matches_prefix {
                j.output_file = match (&new_rel, matches_exact, j.output_file.as_deref()) {
                    (Some(nr), true, _) => Some(nr.clone()),
                    (Some(nr), false, Some(cur)) => Some(format!("{nr}{}", &cur[old_rel.len()..])),
                    _ => None,
                };
                if j.output_file.is_none() {
                    j.output_size = None;
                }
                j.updated_at = now.clone();
                updated_jobs.push(j.clone());
            }
        }
    }
    if !updated_jobs.is_empty() {
        persist_jobs(state).await;
        for j in updated_jobs {
            broadcast_state(state, &j);
        }
    }
    let _ = state
        .events_tx
        .send(json!({"type": "files_changed"}).to_string());
}

async fn api_delete_file(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let (path, rel_clean) = match resolve_safe_rel_path(&state.config.download_dir, &name, true) {
        Ok(res) if !res.1.is_empty() => res,
        Ok(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid filename"})),
            )
                .into_response()
        }
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };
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

    state.thumbs.cleanup_for_rel(&rel_clean).await;
    sync_jobs_after_fs_change(&state, &rel_clean, None).await;
    Json(json!({"ok": true, "deleted_file": rel_clean})).into_response()
}

async fn api_fs_list(
    _user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<FsPathQuery>,
) -> Response {
    let rel = q.path.as_deref().unwrap_or("");
    match list_directory(&state.config.download_dir, rel).await {
        Ok((cur_path, parent, breadcrumbs, items)) => {
            let total_files = items.iter().filter(|x| !x.is_dir).count();
            let total_dirs = items.iter().filter(|x| x.is_dir).count();
            let folder_bytes: u64 = items.iter().map(|x| x.size).sum();
            let (disk_total, disk_used, disk_free) =
                disk_space_for(&state.config.download_dir).await;
            let items_json: Vec<Value> = items
                .into_iter()
                .map(|it| {
                    let mut v = serde_json::to_value(&it).unwrap_or(Value::Null);
                    if !it.is_dir {
                        let (exp, sig) = state.auth.sign_file_link(&it.path, FILE_LINK_TTL_SECS);
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("exp".to_string(), json!(exp));
                            obj.insert("sig".to_string(), json!(sig));
                        }
                    }
                    v
                })
                .collect();
            Json(json!({
                "path": cur_path,
                "parent": parent,
                "breadcrumbs": breadcrumbs,
                "items": items_json,
                "summary": {
                    "dirs": total_dirs,
                    "files": total_files,
                    "folder_bytes": folder_bytes,
                    "disk_total_bytes": disk_total,
                    "disk_used_bytes": disk_used,
                    "disk_free_bytes": disk_free
                }
            }))
            .into_response()
        }
        Err((st, msg)) => (st, Json(json!({"error": msg}))).into_response(),
    }
}

async fn api_fs_mkdir(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<FsMkdirBody>,
) -> Response {
    let dir_name = match validate_single_entry_name(&body.name) {
        Ok(n) => n,
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };
    let parent_rel = body.path.as_deref().unwrap_or("");
    let (parent_abs, parent_clean) =
        match resolve_safe_rel_path(&state.config.download_dir, parent_rel, true) {
            Ok(res) => res,
            Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
        };
    let target = parent_abs.join(&dir_name);
    if target.exists() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "A file or folder with that name already exists"})),
        )
            .into_response();
    }
    if let Err(e) = tokio::fs::create_dir(&target).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to create folder: {e}")})),
        )
            .into_response();
    }
    let rel_created = if parent_clean.is_empty() {
        dir_name
    } else {
        format!("{parent_clean}/{dir_name}")
    };
    let _ = state
        .events_tx
        .send(json!({"type": "files_changed"}).to_string());
    Json(json!({"ok": true, "path": rel_created})).into_response()
}

async fn api_fs_rename(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<FsRenameBody>,
) -> Response {
    let (src_abs, src_clean) = match resolve_safe_rel_path(&state.config.download_dir, &body.path, true) {
        Ok(res) if !res.1.is_empty() => res,
        Ok(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Cannot rename download root"})),
            )
                .into_response()
        }
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };

    let current_name = src_abs
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let target_name = match body.new_name.as_deref() {
        Some(raw) => match validate_single_entry_name(raw) {
            Ok(n) => n,
            Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
        },
        None => current_name,
    };

    let dest_parent_rel = match body.dest_dir.as_deref() {
        Some(d) => d,
        None => src_clean.rsplit_once('/').map(|(p, _)| p).unwrap_or(""),
    };
    let (dest_parent_abs, dest_parent_clean) =
        match resolve_safe_rel_path(&state.config.download_dir, dest_parent_rel, true) {
            Ok(res) => res,
            Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
        };
    let dest_abs = dest_parent_abs.join(&target_name);
    if dest_abs == src_abs {
        return Json(json!({"ok": true, "path": src_clean})).into_response();
    }
    if dest_abs.exists() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "Target file or folder already exists"})),
        )
            .into_response();
    }
    if src_abs.is_dir() && dest_parent_abs.starts_with(&src_abs) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Cannot move a folder inside itself"})),
        )
            .into_response();
    }
    if let Err(e) = tokio::fs::rename(&src_abs, &dest_abs).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Rename/move failed: {e}")})),
        )
            .into_response();
    }
    let new_rel = if dest_parent_clean.is_empty() {
        target_name
    } else {
        format!("{dest_parent_clean}/{target_name}")
    };
    state.thumbs.move_for_rename(&src_clean, &new_rel).await;
    sync_jobs_after_fs_change(&state, &src_clean, Some(new_rel.clone())).await;
    Json(json!({"ok": true, "path": new_rel})).into_response()
}

async fn api_fs_delete(
    _user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<FsPathQuery>,
) -> Response {
    let rel = q.path.as_deref().unwrap_or("");
    let (target_abs, rel_clean) = match resolve_safe_rel_path(&state.config.download_dir, rel, true) {
        Ok(res) if !res.1.is_empty() => res,
        Ok(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Cannot delete root folder"})),
            )
                .into_response()
        }
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };
    let meta = match tokio::fs::metadata(&target_abs).await {
        Ok(m) => m,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "Path not found"})),
            )
                .into_response()
        }
    };
    let res = if meta.is_dir() {
        tokio::fs::remove_dir_all(&target_abs).await
    } else {
        tokio::fs::remove_file(&target_abs).await
    };
    if let Err(e) = res {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Delete failed: {e}")})),
        )
            .into_response();
    }
    state.thumbs.cleanup_for_prefix(&rel_clean).await;
    sync_jobs_after_fs_change(&state, &rel_clean, None).await;
    Json(json!({"ok": true, "deleted": rel_clean, "is_dir": meta.is_dir()})).into_response()
}

async fn api_fs_upload(
    _user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<FsUploadQuery>,
    req: Request,
) -> Response {
    let clean_name = match validate_single_entry_name(&q.filename) {
        Ok(n) => n,
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };
    let dir_rel = q.path.as_deref().unwrap_or("");
    let (dir_abs, dir_clean) =
        match resolve_safe_rel_path(&state.config.download_dir, dir_rel, true) {
            Ok(res) => res,
            Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
        };
    let final_name = unique_filename(&dir_abs, &clean_name);
    let final_path = dir_abs.join(&final_name);
    let part_path = dir_abs.join(format!(
        ".{}.part_{}",
        final_name,
        Utc::now().timestamp_millis()
    ));

    let mut out_file = match tokio::fs::File::create(&part_path).await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Create file failed: {e}")})),
            )
                .into_response()
        }
    };
    let stream = req
        .into_body()
        .into_data_stream()
        .map_err(std::io::Error::other);
    let mut reader = StreamReader::new(stream);
    let written = match tokio::io::copy(&mut reader, &mut out_file).await {
        Ok(n) => n,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Upload stream failed: {e}")})),
            )
                .into_response();
        }
    };
    if tokio::fs::rename(&part_path, &final_path).await.is_err() {
        let _ = tokio::fs::remove_file(&part_path).await;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Failed committing uploaded file"})),
        )
            .into_response();
    }
    let rel_saved = if dir_clean.is_empty() {
        final_name.clone()
    } else {
        format!("{dir_clean}/{final_name}")
    };
    state.thumbs.cleanup_for_rel(&rel_saved).await;
    if is_video_rel_path(&rel_saved) {
        state.thumbs.spawn_ensure(rel_saved.clone());
    }
    let _ = state
        .events_tx
        .send(json!({"type": "files_changed"}).to_string());
    Json(json!({"ok": true, "path": rel_saved, "name": final_name, "size": written}))
        .into_response()
}

async fn api_aria2_status(_user: AuthUser, State(state): State<AppState>) -> impl IntoResponse {
    Json(
        aria2_snapshot(
            &state.client,
            &state.config.aria2_rpc_url,
            &state.config.aria2_rpc_secret,
            &state.config.download_dir,
        )
        .await,
    )
}

async fn resolve_aria2_target_dir(
    root: &Path,
    dir_rel: &str,
) -> Result<std::path::PathBuf, (StatusCode, &'static str)> {
    let (target_dir, _) = resolve_safe_rel_path(root, dir_rel, false)?;
    if tokio::fs::create_dir_all(&target_dir).await.is_err() {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "Could not create subfolder"));
    }
    let (canon_dir, _) = resolve_safe_rel_path(root, dir_rel, true)?;
    Ok(canon_dir)
}

async fn api_aria2_add(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<Aria2AddBody>,
) -> Response {
    let dir_rel = body.dir.as_deref().unwrap_or("");
    let target_dir = match resolve_aria2_target_dir(&state.config.download_dir, dir_rel).await {
        Ok(d) => d,
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };
    let clean_urls: Vec<String> = body
        .urls
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_urls.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Provide at least one valid http(s) or magnet URI"})),
        )
            .into_response();
    }
    let conns = body.connections.unwrap_or(8);
    let separate = body.separate_tasks.unwrap_or(false) && clean_urls.len() > 1;
    if separate {
        let mut gids = Vec::new();
        let mut errors = Vec::new();
        for u in clean_urls {
            match aria2_add_uris(
                &state.client,
                &state.config.aria2_rpc_url,
                &state.config.aria2_rpc_secret,
                &target_dir,
                vec![u.clone()],
                None,
                conns,
                body.headers.clone(),
                Some(&body.options),
            )
            .await
            {
                Ok(gid) => gids.push(gid),
                Err(e) => errors.push(format!("{u}: {e}")),
            }
        }
        if gids.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": errors.join("; "), "errors": errors})),
            )
                .into_response();
        }
        return Json(json!({"ok": true, "gid": gids[0], "gids": gids, "errors": errors}))
            .into_response();
    }
    match aria2_add_uris(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        &target_dir,
        clean_urls,
        body.filename,
        conns,
        body.headers,
        Some(&body.options),
    )
    .await
    {
        Ok(gid) => Json(json!({"ok": true, "gid": gid, "gids": [gid]})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_add_torrent(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<Aria2TorrentUploadBody>,
) -> Response {
    let dir_rel = body.dir.as_deref().unwrap_or("");
    let target_dir = match resolve_aria2_target_dir(&state.config.download_dir, dir_rel).await {
        Ok(d) => d,
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };
    let raw_b64 = body
        .data_base64
        .split_once(',')
        .map(|(_, rest)| rest)
        .unwrap_or(&body.data_base64)
        .trim();
    let bytes = match B64STD.decode(raw_b64) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid base64 torrent payload: {e}")})),
            )
                .into_response()
        }
    };
    let inferred_kind = body
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| {
            let fname_low = body.filename.as_deref().unwrap_or("").to_ascii_lowercase();
            if fname_low.ends_with(".metalink") || fname_low.ends_with(".meta4") {
                "metalink".to_string()
            } else {
                "torrent".to_string()
            }
        });
    match aria2_add_encoded_file(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        &target_dir,
        &inferred_kind,
        &bytes,
        Some(&body.options),
    )
    .await
    {
        Ok(gid) => Json(json!({"ok": true, "gid": gid, "kind": inferred_kind})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_torrent_from_file(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<Aria2TorrentFromFileBody>,
) -> Response {
    let (src_abs, src_clean) =
        match resolve_safe_rel_path(&state.config.download_dir, &body.path, true) {
            Ok(res) if !res.1.is_empty() => res,
            Ok(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "Invalid torrent file path"})),
                )
                    .into_response()
            }
            Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
        };
    let low = src_clean.to_ascii_lowercase();
    let kind = if low.ends_with(".metalink") || low.ends_with(".meta4") {
        "metalink"
    } else if low.ends_with(".torrent") {
        "torrent"
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Selected file must be a .torrent, .metalink, or .meta4 file"})),
        )
            .into_response();
    };
    let bytes = match tokio::fs::read(&src_abs).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Failed reading file: {e}")})),
            )
                .into_response()
        }
    };
    let default_dir = src_clean.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let dir_rel = body.dir.as_deref().unwrap_or(default_dir);
    let target_dir = match resolve_aria2_target_dir(&state.config.download_dir, dir_rel).await {
        Ok(d) => d,
        Err((st, msg)) => return (st, Json(json!({"error": msg}))).into_response(),
    };
    match aria2_add_encoded_file(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        &target_dir,
        kind,
        &bytes,
        Some(&body.options),
    )
    .await
    {
        Ok(gid) => Json(json!({"ok": true, "gid": gid, "kind": kind})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_task_files(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(gid): AxumPath<String>,
) -> Response {
    match aria2_get_files(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        &state.config.download_dir,
        gid.trim(),
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_task_peers(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(gid): AxumPath<String>,
) -> Response {
    match aria2_get_peers(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        gid.trim(),
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_get_task_options(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(gid): AxumPath<String>,
) -> Response {
    match aria2_get_task_options(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        gid.trim(),
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_set_task_options(
    _user: AuthUser,
    State(state): State<AppState>,
    AxumPath(gid): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    match aria2_set_task_options(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        gid.trim(),
        &payload,
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_get_global_options(
    _user: AuthUser,
    State(state): State<AppState>,
) -> Response {
    match aria2_get_global_options(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_set_global_options(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Response {
    match aria2_set_global_options(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        &payload,
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_action(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<Aria2ActionBody>,
) -> Response {
    match aria2_control(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        &state.config.download_dir,
        body.action.trim(),
        body.gid.as_deref(),
    )
    .await
    {
        Ok(res) => {
            if matches!(body.action.trim(), "remove" | "delete_files" | "purge") {
                let _ = state
                    .events_tx
                    .send(json!({"type": "files_changed"}).to_string());
            }
            Json(json!({"ok": true, "result": res["result"], "deleted_files": res.get("deleted_files")})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_aria2_jsonrpc(
    _user: AuthUser,
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Response {
    match forward_jsonrpc_raw(
        &state.client,
        &state.config.aria2_rpc_url,
        &state.config.aria2_rpc_secret,
        payload,
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32000, "message": e }
            })),
        )
            .into_response(),
    }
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

fn rfc5987_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for &b in input.as_bytes() {
        let is_attr_char = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if is_attr_char {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn build_content_disposition(name: &str, attachment: bool) -> String {
    let kind = if attachment { "attachment" } else { "inline" };
    let ascii_fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() && !matches!(c, '"' | '\\' | '/' | ';') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let fallback = if ascii_fallback.trim().is_empty() {
        "download".to_string()
    } else {
        ascii_fallback
    };
    let encoded = rfc5987_encode(name);
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn parse_byte_range(range_hdr: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = range_hdr.trim().strip_prefix("bytes=")?.trim();
    if spec.is_empty() || spec.contains(',') {
        return None;
    }
    let (s_str, e_str) = spec.split_once('-')?;
    let s_str = s_str.trim();
    let e_str = e_str.trim();
    if total == 0 {
        return Some(Err(()));
    }
    if s_str.is_empty() {
        let suffix = match e_str.parse::<u64>() {
            Ok(v) if v > 0 => v,
            _ => return Some(Err(())),
        };
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start = match s_str.parse::<u64>() {
        Ok(v) => v,
        Err(_) => return Some(Err(())),
    };
    if start >= total {
        return Some(Err(()));
    }
    let end = if e_str.is_empty() {
        total - 1
    } else {
        match e_str.parse::<u64>() {
            Ok(v) if v >= start => v.min(total - 1),
            _ => return Some(Err(())),
        }
    };
    Some(Ok((start, end)))
}

async fn api_thumbs_status(
    State(state): State<AppState>,
    AxumPath(rel_req): AxumPath<String>,
    Query(q): Query<FileDownloadQuery>,
    headers: HeaderMap,
) -> Response {
    let (path, rel_clean) = match resolve_safe_rel_path(&state.config.download_dir, &rel_req, true) {
        Ok(res) if !res.1.is_empty() => res,
        _ => return (StatusCode::BAD_REQUEST, Json(json!({"error": "Invalid path"}))).into_response(),
    };
    let signed_ok = matches!((q.exp, q.sig.as_deref()), (Some(exp), Some(sig)) if state.auth.verify_file_signature(&rel_clean, exp, sig));
    if !signed_ok && !has_valid_session_auth(&headers, &state.auth) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "Authentication required"}))).into_response();
    }
    if !is_video_rel_path(&rel_clean) {
        return Json(json!({"status": "unsupported"})).into_response();
    }
    if !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "File not found"}))).into_response();
    }
    if let Some(meta) = state.thumbs.get_fresh_meta(&rel_clean).await {
        let (exp, sig) = state.auth.sign_file_link(&format!("thumb:{}", meta.key), FILE_LINK_TTL_SECS);
        let qs = format!("v={}&exp={exp}&sig={sig}", meta.version);
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "private, no-store")],
            Json(json!({
                "status": "ready",
                "key": meta.key,
                "version": meta.version,
                "sprite_url": format!("/api/thumb-asset/{}/{SPRITE_FILENAME}?{qs}", meta.key),
                "vtt_url": format!("/api/thumb-asset/{}/{VTT_FILENAME}?{qs}", meta.key),
                "width": meta.width,
                "height": meta.height,
                "columns": meta.columns,
                "rows": meta.rows,
                "count": meta.count,
                "interval_secs": meta.interval_secs,
                "duration_secs": meta.duration_secs,
            })),
        )
            .into_response();
    }
    state.thumbs.spawn_ensure(rel_clean);
    (
        StatusCode::ACCEPTED,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(json!({"status": "generating"})),
    )
        .into_response()
}

async fn api_serve_thumb_asset(
    method: Method,
    State(state): State<AppState>,
    AxumPath((key, asset)): AxumPath<(String, String)>,
    Query(q): Query<FileDownloadQuery>,
    headers: HeaderMap,
) -> Response {
    if !is_valid_thumb_key(&key) || !is_valid_thumb_asset(&asset) {
        return (StatusCode::BAD_REQUEST, "Invalid thumbnail asset").into_response();
    }
    let scope = format!("thumb:{key}");
    let signed_ok = matches!((q.exp, q.sig.as_deref()), (Some(exp), Some(sig)) if state.auth.verify_file_signature(&scope, exp, sig));
    if !signed_ok && !has_valid_session_auth(&headers, &state.auth) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "Authentication required"}))).into_response();
    }
    let Some(path) = state.thumbs.asset_path(&key, &asset) else {
        return (StatusCode::BAD_REQUEST, "Invalid thumbnail asset").into_response();
    };
    let file = match File::open(&path).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "Thumbnail not found").into_response(),
    };
    let meta = match file.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return (StatusCode::NOT_FOUND, "Thumbnail not found").into_response(),
    };
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let etag = format!("\"{:x}-{mtime_secs:x}\"", meta.len());
    let content_type = if asset.ends_with(".vtt") {
        "text/vtt; charset=utf-8"
    } else {
        "image/jpeg"
    };

    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == etag || v.trim() == "*")
    {
        return axum::http::Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &etag)
            .header(header::CACHE_CONTROL, "private, max-age=604800, immutable")
            .body(axum::body::Body::empty())
            .unwrap();
    }

    let builder = axum::http::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, meta.len())
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, "private, max-age=604800, immutable")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");

    if method == Method::HEAD {
        return builder.body(axum::body::Body::empty()).unwrap();
    }
    let stream = ReaderStream::with_capacity(file, 64 * 1024);
    builder.body(axum::body::Body::from_stream(stream)).unwrap()
}

async fn api_serve_file(
    method: Method,
    State(state): State<AppState>,
    AxumPath(rel_req): AxumPath<String>,
    Query(q): Query<FileDownloadQuery>,
    headers: HeaderMap,
) -> Response {
    let (path, rel_clean) = match resolve_safe_rel_path(&state.config.download_dir, &rel_req, true) {
        Ok(res) if !res.1.is_empty() => res,
        _ => return (StatusCode::BAD_REQUEST, "Invalid filename").into_response(),
    };
    let signed_ok = matches!((q.exp, q.sig.as_deref()), (Some(exp), Some(sig)) if state.auth.verify_file_signature(&rel_clean, exp, sig));
    if !signed_ok && !has_valid_session_auth(&headers, &state.auth) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required", "login_url": "/login"})),
        )
            .into_response();
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&rel_clean)
        .to_string();
    let mut file = match File::open(&path).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "File not found").into_response(),
    };
    let meta = match file.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return (StatusCode::NOT_FOUND, "File not found").into_response(),
    };
    let total = meta.len();
    let content_type = detect_mime_type(&name);
    let disp = build_content_disposition(&name, q.dl == Some(1));

    let mtime_pair = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()));
    let etag = match mtime_pair {
        Some((secs, nanos)) => format!("\"{total:x}-{secs:x}-{nanos:x}\""),
        None => format!("\"{total:x}\""),
    };
    let last_modified = meta.modified().ok().map(|t| {
        chrono::DateTime::<Utc>::from(t)
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string()
    });

    let apply_common_headers = |mut builder: axum::http::response::Builder| {
        builder = builder
            .header(header::CONTENT_TYPE, content_type)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_DISPOSITION, &disp)
            .header(header::CACHE_CONTROL, "private, no-store, no-transform")
            .header(header::VARY, "Origin, Range")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::ETAG, &etag);
        if let Some(lm) = &last_modified {
            builder = builder.header(header::LAST_MODIFIED, lm);
        }
        builder
    };

    let if_range_allows = headers
        .get(header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| {
            let v = raw.trim();
            v == etag || last_modified.as_deref().map(|lm| v == lm).unwrap_or(false)
        })
        .unwrap_or(true);

    if if_range_allows {
        if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            match parse_byte_range(range_hdr, total) {
                Some(Ok((start, end))) => {
                    let len = end - start + 1;
                    let builder = apply_common_headers(
                        Response::builder().status(StatusCode::PARTIAL_CONTENT),
                    )
                    .header(header::CONTENT_LENGTH, len.to_string())
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
                    if method == Method::HEAD {
                        return builder.body(axum::body::Body::empty()).unwrap();
                    }
                    if file.seek(SeekFrom::Start(start)).await.is_err() {
                        return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to seek file")
                            .into_response();
                    }
                    let stream = ReaderStream::new(file.take(len));
                    return builder.body(axum::body::Body::from_stream(stream)).unwrap();
                }
                Some(Err(())) => {
                    return apply_common_headers(
                        Response::builder().status(StatusCode::RANGE_NOT_SATISFIABLE),
                    )
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .header(header::CONTENT_LENGTH, "0")
                    .body(axum::body::Body::empty())
                    .unwrap();
                }
                None => {}
            }
        }
    }

    let builder = apply_common_headers(Response::builder().status(StatusCode::OK))
        .header(header::CONTENT_LENGTH, total.to_string());
    if method == Method::HEAD {
        return builder.body(axum::body::Body::empty()).unwrap();
    }
    let stream = ReaderStream::new(file);
    builder.body(axum::body::Body::from_stream(stream)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_range_parsing_covers_open_closed_suffix_and_oob() {
        assert_eq!(parse_byte_range("bytes=0-0", 100), Some(Ok((0, 0))));
        assert_eq!(parse_byte_range("bytes=0-", 100), Some(Ok((0, 99))));
        assert_eq!(parse_byte_range("bytes=10-500", 100), Some(Ok((10, 99))));
        assert_eq!(parse_byte_range("bytes=-25", 100), Some(Ok((75, 99))));
        assert_eq!(parse_byte_range("bytes=-500", 100), Some(Ok((0, 99))));
        assert_eq!(parse_byte_range("bytes=100-", 100), Some(Err(())));
        assert_eq!(parse_byte_range("bytes=50-10", 100), Some(Err(())));
        assert_eq!(parse_byte_range("bytes=0-0", 0), Some(Err(())));
        assert_eq!(parse_byte_range("bytes=0-1, 2-3", 100), None);
    }

    #[test]
    fn content_disposition_preserves_spaces_and_unicode_extension() {
        let header = build_content_disposition("SPSG-06 NET (HD) 日本語.mp4", true);
        assert!(header.starts_with("attachment; filename=\""));
        assert!(header.contains(".mp4\""));
        assert!(header.contains("filename*=UTF-8''SPSG-06%20NET%20%28HD%29%20%E6%97%A5%E6%9C%AC%E8%AA%9E.mp4"));
    }

    #[test]
    fn stored_zip_builder_writes_valid_headers_and_crc() {
        let z = build_stored_zip(&[
            ("demo/a.txt", b"hello"),
            ("demo/sub/b.bin", &[1, 2, 3, 4]),
        ]);
        assert!(z.starts_with(b"PK\x03\x04"));
        assert!(z.windows(4).any(|w| w == b"PK\x01\x02"));
        let eocd = z.windows(4).rposition(|w| w == b"PK\x05\x06").expect("eocd");
        let total = u16::from_le_bytes([z[eocd + 10], z[eocd + 11]]);
        assert_eq!(total, 2);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

}
