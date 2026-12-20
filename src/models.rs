use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Inspecting,
    Downloading,
    Paused,
    Muxing,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadMode {
    Auto,
    Parallel,
    Ffmpeg,
    Aria2,
    Extension(String),
}

impl DownloadMode {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Parallel => "parallel",
            Self::Ffmpeg => "ffmpeg",
            Self::Aria2 => "aria2",
            Self::Extension(id) => id.as_str(),
        }
    }

    pub fn extension_id(&self) -> Option<&str> {
        match self {
            Self::Extension(id) => Some(id.as_str()),
            _ => None,
        }
    }
}

impl Default for DownloadMode {
    fn default() -> Self {
        Self::Auto
    }
}

impl Serialize for DownloadMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DownloadMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "auto" => Ok(Self::Auto),
            "parallel" => Ok(Self::Parallel),
            "ffmpeg" => Ok(Self::Ffmpeg),
            "aria2" => Ok(Self::Aria2),
            "" => Ok(Self::Auto),
            other if other
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') =>
            {
                Ok(Self::Extension(other.to_string()))
            }
            _ => Err(serde::de::Error::custom(format!("invalid download mode: {raw}"))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    pub id: String,
    pub url: String,
    pub title: String,
    pub filename: String,
    pub mode: DownloadMode,
    pub resolved_mode: String,
    pub status: JobStatus,
    pub connections: usize,
    pub segments_total: usize,
    pub segments_done: usize,
    #[serde(default)]
    pub segments_skipped: usize,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub progress_pct: f64,
    pub error: Option<String>,
    pub output_file: Option<String>,
    pub output_size: Option<u64>,
    #[serde(default)]
    pub temp_target: Option<String>,
    #[serde(default)]
    pub crc32: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub verified_bytes: Option<u64>,
    #[serde(default)]
    pub verified_streams: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Opaque, non-secret metadata persisted for extension-owned jobs (retry/resume hints).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext_meta: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateDownloadRequest {
    pub url: String,
    pub filename: Option<String>,
    #[serde(default)]
    pub mode: DownloadMode,
    pub connections: Option<usize>,
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    /// Generic extension options payload (or passed via a field matching `<ext-id>`).
    #[serde(default)]
    pub ext: Option<Value>,
    #[serde(flatten, default)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ResumeDownloadRequest {
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    /// Generic extension options patch payload (or passed via a field matching `<ext-id>`).
    #[serde(default)]
    pub ext: Option<Value>,
    #[serde(flatten, default)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateConnectionsRequest {
    pub connections: usize,
}

#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub file_name: String,
    pub file_size: u64,
    pub crc32: Option<String>,
    pub sha256: Option<String>,
    pub verified_bytes: Option<u64>,
    pub verified_streams: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InspectRequest {
    pub url: String,
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VariantInfo {
    pub url: String,
    pub bandwidth: u64,
    pub resolution: Option<String>,
    pub codecs: Option<String>,
    pub label: String,
    pub estimated_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectResponse {
    pub kind: String,
    pub variants: Vec<VariantInfo>,
    pub segment_count: Option<usize>,
    pub duration_secs: Option<f64>,
    pub estimated_bytes: Option<u64>,
    pub encrypted: bool,
    pub is_live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments_probed: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments_healthy: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments_broken: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_name: Option<String>,
}

pub const DEFAULT_OPERATOR_USER: &str = "root";
pub const DEFAULT_OPERATOR_PASS: &str = "Password@1234";

fn env_any(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let trimmed = v.trim().to_string();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub bind_addr: String,
    pub username: String,
    pub password: String,
    pub env_user_set: bool,
    pub env_pass_set: bool,
    pub download_dir: PathBuf,
    pub data_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub aria2_rpc_url: String,
    pub aria2_rpc_secret: String,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let env_user = env_any(&["NESTHUB_USER", "HLS_USER"]);
        let env_pass = env_any(&["NESTHUB_PASS", "HLS_PASS"]);
        let default_temp = std::env::temp_dir()
            .join("nesthub")
            .to_string_lossy()
            .into_owned();
        Self {
            bind_addr: env_any(&["NESTHUB_BIND", "HLS_BIND"])
                .unwrap_or_else(|| "127.0.0.1:8090".to_string()),
            env_user_set: env_user.is_some(),
            env_pass_set: env_pass.is_some(),
            username: env_user.unwrap_or_else(|| DEFAULT_OPERATOR_USER.to_string()),
            password: env_pass.unwrap_or_else(|| DEFAULT_OPERATOR_PASS.to_string()),
            download_dir: PathBuf::from(
                env_any(&["NESTHUB_DOWNLOAD_DIR", "HLS_DOWNLOAD_DIR"])
                    .unwrap_or_else(|| "./downloads".to_string()),
            ),
            data_dir: PathBuf::from(
                env_any(&["NESTHUB_DATA_DIR", "HLS_DATA_DIR"])
                    .unwrap_or_else(|| "./data".to_string()),
            ),
            temp_dir: PathBuf::from(
                env_any(&["NESTHUB_TEMP_DIR", "HLS_TEMP_DIR"]).unwrap_or(default_temp),
            ),
            aria2_rpc_url: env_any(&["ARIA2_RPC_URL"])
                .unwrap_or_else(|| "http://127.0.0.1:6800/jsonrpc".to_string()),
            aria2_rpc_secret: std::env::var("ARIA2_RPC_SECRET").unwrap_or_default(),
        }
    }
}
