use crate::auth::AuthManager;
use crate::models::{DownloadJob, DownloadOutcome};
use axum::Router;
use serde::Serialize;
use serde_json::Value;
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize},
        Arc,
    },
};
use tokio::sync::{broadcast, Notify};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type JobUpdater = Arc<dyn Fn(Box<dyn FnOnce(&mut DownloadJob) + Send>) + Send + Sync>;

/// Shared runtime services passed by core NestHub to registered extensions.
#[derive(Clone)]
pub struct ExtHost {
    pub download_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub data_dir: PathBuf,
    pub auth: Arc<AuthManager>,
    pub events_tx: broadcast::Sender<String>,
    pub http_client: reqwest::Client,
    pub aria2_rpc_url: String,
    pub aria2_rpc_secret: String,
}

/// Per-job execution context passed to `DownloadExtension::run_job`.
pub struct ExtJobContext {
    pub host: ExtHost,
    pub job_id: String,
    pub url: String,
    pub filename: Option<String>,
    pub resume_target: Option<String>,
    pub allow_resume: bool,
    pub desired_connections: Arc<AtomicUsize>,
    pub rescale_notify: Arc<Notify>,
    pub cancel_flag: Arc<AtomicBool>,
    pub pause_flag: Arc<AtomicBool>,
    pub update: JobUpdater,
}

impl ExtJobContext {
    pub fn emit_update(&self, f: impl FnOnce(&mut DownloadJob) + Send + 'static) {
        (self.update)(Box::new(f));
    }
}

/// Canonicalized enqueue plan returned by `DownloadExtension::prepare_job`.
#[derive(Debug, Clone)]
pub struct ExtJobPlan {
    pub canonical_url: String,
    pub ext_opts: Value,
    pub ext_meta: Option<Value>,
    pub default_connections: Option<usize>,
}

/// Merged resume/retry plan returned by `DownloadExtension::prepare_resume`.
#[derive(Debug, Clone)]
pub struct ExtResumePlan {
    pub canonical_url: Option<String>,
    pub ext_opts: Option<Value>,
    pub ext_meta: Option<Value>,
}

/// Connection count option shown in the shared queue card selector.
#[derive(Debug, Clone, Serialize)]
pub struct ExtConnPreset {
    pub value: String,
    pub label: String,
}

/// Public extension metadata returned by `GET /api/extensions` (auth-protected).
#[derive(Debug, Clone, Serialize)]
pub struct ExtUiManifest {
    pub id: String,
    pub label: String,
    pub description: String,
    pub path: String,
    pub max_connections: usize,
    pub conn_presets: Vec<ExtConnPreset>,
    pub has_css: bool,
    pub has_view: bool,
    pub has_js: bool,
}

/// Optional static UI assets mounted under `/ext/<id>/*` (auth-protected).
#[derive(Debug, Clone)]
pub struct ExtUiBundle {
    pub css: Option<&'static str>,
    pub view_html: Option<&'static str>,
    pub app_js: Option<&'static str>,
}

/// Extension interface allowing optional local or third-party download engines
/// to integrate cleanly with NestHub without coupling to the core crate.
pub trait DownloadExtension: Send + Sync {
    /// Short lowercase identifier (used for `/<id>/`, `/ext/<id>/*`, and `mode`).
    fn id(&self) -> &'static str;

    /// Display label rendered in navigation tabs and engine badges.
    fn label(&self) -> &'static str;

    /// Concise description shown in the Extensions catalog view.
    fn description(&self) -> &'static str {
        ""
    }

    /// Trailing-slash dashboard route path, e.g. `"/my-ext/"`.
    fn route_path(&self) -> &'static str;

    /// Maximum allowed concurrent connections for jobs owned by this extension.
    fn max_connections(&self) -> usize {
        32
    }

    /// Connection preset choices exposed to the shared dashboard queue cards.
    fn conn_presets(&self) -> Vec<ExtConnPreset> {
        vec![1, 4, 8, 16, 32]
            .into_iter()
            .map(|n| ExtConnPreset {
                value: n.to_string(),
                label: format!("{n}x"),
            })
            .collect()
    }

    /// Optional static CSS, HTML view markup, and JS module served behind auth.
    fn ui_bundle(&self) -> Option<ExtUiBundle> {
        None
    }

    /// Optional startup hook called before the HTTP server begins listening.
    fn init(&self, _host: ExtHost) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Optional HTTP routes contributed by the extension (automatically wrapped
    /// with core authentication middleware by the host router).
    fn routes(&self, _host: ExtHost) -> Router {
        Router::new()
    }

    /// Returns true if an `auto` mode request should be routed to this extension.
    fn matches_input(&self, _url: &str, _ext_opts: Option<&Value>) -> bool {
        false
    }

    /// Validates and canonicalizes a new job before enqueueing it.
    fn prepare_job<'a>(
        &'a self,
        _host: &'a ExtHost,
        url: &'a str,
        ext_opts: &'a Value,
    ) -> BoxFuture<'a, Result<ExtJobPlan, String>> {
        let canonical_url = url.to_string();
        let ext_opts = ext_opts.clone();
        Box::pin(async move {
            Ok(ExtJobPlan {
                canonical_url,
                ext_opts,
                ext_meta: None,
                default_connections: None,
            })
        })
    }

    /// Validates and merges options when retrying or resuming an existing job.
    fn prepare_resume<'a>(
        &'a self,
        _host: &'a ExtHost,
        _job: &'a DownloadJob,
        _new_url: Option<&'a str>,
        _patch_opts: Option<&'a Value>,
        _allow_resume: bool,
    ) -> BoxFuture<'a, Result<ExtResumePlan, String>> {
        Box::pin(async {
            Ok(ExtResumePlan {
                canonical_url: None,
                ext_opts: None,
                ext_meta: None,
            })
        })
    }

    /// Executes a download job owned by this extension.
    fn run_job(
        &self,
        ctx: ExtJobContext,
        ext_opts: Value,
    ) -> BoxFuture<'_, Result<DownloadOutcome, String>>;

    /// Builds the manifest entry advertised to the web dashboard.
    fn manifest(&self) -> ExtUiManifest {
        let bundle = self.ui_bundle();
        ExtUiManifest {
            id: self.id().to_string(),
            label: self.label().to_string(),
            description: self.description().to_string(),
            path: self.route_path().to_string(),
            max_connections: self.max_connections(),
            conn_presets: self.conn_presets(),
            has_css: bundle.as_ref().and_then(|b| b.css).is_some(),
            has_view: bundle.as_ref().and_then(|b| b.view_html).is_some(),
            has_js: bundle.as_ref().and_then(|b| b.app_js).is_some(),
        }
    }
}
