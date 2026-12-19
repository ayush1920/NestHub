use crate::models::{DEFAULT_OPERATOR_PASS, DEFAULT_OPERATOR_USER};
use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
    sync::Arc,
};

type HmacSha256 = Hmac<Sha256>;

pub const SESSION_COOKIE_NAME: &str = "nesthub_session";
pub const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;
pub const FILE_LINK_TTL_SECS: i64 = 7 * 24 * 3600;
const CREDENTIALS_FILE: &str = "credentials.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenClaims {
    pub sub: String,
    pub exp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCredentials {
    username: String,
    salt_hex: String,
    password_hash_hex: String,
}

#[derive(Clone)]
enum PasswordVerifier {
    Plain(String),
    Hashed { salt: Vec<u8>, digest: Vec<u8> },
}

#[derive(Clone)]
pub struct AuthManager {
    secret: Vec<u8>,
    username: String,
    verifier: PasswordVerifier,
}

impl AuthManager {
    pub fn load_or_init(
        data_dir: &Path,
        env_user: String,
        env_pass: String,
        env_user_set: bool,
        env_pass_set: bool,
        force_setup: bool,
    ) -> Result<Self, String> {
        fs::create_dir_all(data_dir).map_err(|e| format!("create data_dir: {e}"))?;
        let secret_path = data_dir.join("secret.key");
        let secret = if let Ok(env_secret) =
            std::env::var("NESTHUB_SECRET").or_else(|_| std::env::var("HLS_SECRET"))
        {
            env_secret.into_bytes()
        } else if secret_path.exists() {
            let raw = fs::read(&secret_path).map_err(|e| format!("read secret.key: {e}"))?;
            if raw.len() >= 32 {
                raw
            } else {
                Self::generate_and_save_secret(&secret_path)?
            }
        } else {
            Self::generate_and_save_secret(&secret_path)?
        };

        let creds_path = data_dir.join(CREDENTIALS_FILE);
        if env_pass_set && !force_setup {
            let effective_user = if env_user_set {
                env_user
            } else {
                DEFAULT_OPERATOR_USER.to_string()
            };
            return Ok(Self {
                secret,
                username: effective_user,
                verifier: PasswordVerifier::Plain(env_pass),
            });
        }

        if creds_path.exists() && !force_setup {
            if let Ok(raw) = fs::read_to_string(&creds_path) {
                if let Ok(stored) = serde_json::from_str::<StoredCredentials>(&raw) {
                    if let (Ok(salt), Ok(digest)) = (
                        hex::decode(&stored.salt_hex),
                        hex::decode(&stored.password_hash_hex),
                    ) {
                        if !salt.is_empty() && !digest.is_empty() {
                            let effective_user = if env_user_set {
                                env_user
                            } else {
                                stored.username
                            };
                            return Ok(Self {
                                secret,
                                username: effective_user,
                                verifier: PasswordVerifier::Hashed { salt, digest },
                            });
                        }
                    }
                }
            }
        }

        let interactive = force_setup
            || (io::stdin().is_terminal() && std::env::var("NESTHUB_NO_PROMPT").is_err());

        let (chosen_user, chosen_pass) = if interactive {
            prompt_first_time_credentials(&env_user, DEFAULT_OPERATOR_PASS)?
        } else {
            println!(
                "First-run setup (non-interactive): initialized default operator account (username: {env_user}). Run with --setup to change."
            );
            (env_user, DEFAULT_OPERATOR_PASS.to_string())
        };

        let verifier = save_hashed_credentials(&creds_path, &chosen_user, &chosen_pass)?;
        Ok(Self {
            secret,
            username: chosen_user,
            verifier,
        })
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    fn generate_and_save_secret(path: &Path) -> Result<Vec<u8>, String> {
        let mut buf = random_bytes_32();
        if buf.len() < 32 {
            buf.resize(32, 0x5A);
        }
        fs::write(path, &buf).map_err(|e| format!("write secret.key: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        Ok(buf)
    }

    pub fn verify_credentials(&self, user: &str, pass: &str) -> bool {
        if !constant_time_eq(user.as_bytes(), self.username.as_bytes()) {
            return false;
        }
        match &self.verifier {
            PasswordVerifier::Plain(expected) => constant_time_eq(pass.as_bytes(), expected.as_bytes()),
            PasswordVerifier::Hashed { salt, digest } => {
                let candidate = derive_password_digest(salt, pass);
                constant_time_eq(&candidate, digest)
            }
        }
    }

    pub fn issue_token(&self, user: &str) -> Result<String, String> {
        let claims = TokenClaims {
            sub: user.to_string(),
            exp: Utc::now().timestamp() + SESSION_TTL_SECS,
        };
        let payload = serde_json::to_vec(&claims).map_err(|e| e.to_string())?;
        let payload_b64 = B64URL.encode(payload);

        let mut mac = HmacSha256::new_from_slice(&self.secret).map_err(|e| e.to_string())?;
        mac.update(payload_b64.as_bytes());
        let sig_hex = hex::encode(mac.finalize().into_bytes());
        Ok(format!("{payload_b64}.{sig_hex}"))
    }

    pub fn verify_token(&self, token: &str) -> Option<TokenClaims> {
        let (payload_b64, sig_hex) = token.split_once('.')?;
        let sig_bytes = hex::decode(sig_hex).ok()?;

        let mut mac = HmacSha256::new_from_slice(&self.secret).ok()?;
        mac.update(payload_b64.as_bytes());
        mac.verify_slice(&sig_bytes).ok()?;

        let payload_bytes = B64URL.decode(payload_b64).ok()?;
        let claims: TokenClaims = serde_json::from_slice(&payload_bytes).ok()?;
        if claims.exp < Utc::now().timestamp() {
            return None;
        }
        Some(claims)
    }

    pub fn sign_file_link(&self, rel_path: &str, ttl_secs: i64) -> (i64, String) {
        let exp = Utc::now().timestamp() + ttl_secs.max(60);
        let msg = format!("file-dl:v1\n{exp}\n{rel_path}");
        let mut mac = HmacSha256::new_from_slice(&self.secret).expect("hmac key");
        mac.update(msg.as_bytes());
        (exp, hex::encode(mac.finalize().into_bytes()))
    }

    pub fn verify_file_signature(&self, rel_path: &str, exp: i64, sig_hex: &str) -> bool {
        if exp < Utc::now().timestamp() {
            return false;
        }
        let Ok(sig_bytes) = hex::decode(sig_hex.trim()) else {
            return false;
        };
        let msg = format!("file-dl:v1\n{exp}\n{rel_path}");
        let Ok(mut mac) = HmacSha256::new_from_slice(&self.secret) else {
            return false;
        };
        mac.update(msg.as_bytes());
        mac.verify_slice(&sig_bytes).is_ok()
    }
}

fn random_bytes_32() -> Vec<u8> {
    let mut buf = vec![0u8; 32];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(Utc::now().timestamp_nanos_opt().unwrap_or(0).to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.finalize().to_vec()
}

fn derive_password_digest(salt: &[u8], pass: &str) -> Vec<u8> {
    let mut digest = Vec::new();
    let mut h = Sha256::new();
    h.update(salt);
    h.update(pass.as_bytes());
    digest.extend_from_slice(&h.finalize());
    for _ in 0..10_000 {
        let mut round = Sha256::new();
        round.update(&digest);
        round.update(salt);
        digest = round.finalize().to_vec();
    }
    digest
}

fn prompt_first_time_credentials(default_user: &str, default_pass: &str) -> Result<(String, String), String> {
    println!("=== NestHub First-Time Setup ===");
    println!(
        "Press Enter to accept defaults (username: {default_user}, password: {default_pass})."
    );

    print!("Operator username [{default_user}]: ");
    io::stdout().flush().map_err(|e| format!("flush stdout: {e}"))?;
    let mut user_line = String::new();
    io::stdin()
        .read_line(&mut user_line)
        .map_err(|e| format!("read username: {e}"))?;
    let trimmed_user = user_line.trim();
    let chosen_user = if trimmed_user.is_empty() {
        default_user.to_string()
    } else {
        trimmed_user.to_string()
    };

    print!("Operator password [{default_pass}]: ");
    io::stdout().flush().map_err(|e| format!("flush stdout: {e}"))?;
    let mut pass_line = String::new();
    io::stdin()
        .read_line(&mut pass_line)
        .map_err(|e| format!("read password: {e}"))?;
    let trimmed_pass = pass_line.trim_end_matches(&['\r', '\n'][..]);
    let chosen_pass = if trimmed_pass.is_empty() {
        default_pass.to_string()
    } else {
        trimmed_pass.to_string()
    };

    Ok((chosen_user, chosen_pass))
}

fn save_hashed_credentials(
    path: &Path,
    username: &str,
    password: &str,
) -> Result<PasswordVerifier, String> {
    let salt = random_bytes_32()[..16].to_vec();
    let digest = derive_password_digest(&salt, password);
    let stored = StoredCredentials {
        username: username.to_string(),
        salt_hex: hex::encode(&salt),
        password_hash_hex: hex::encode(&digest),
    };
    let raw = serde_json::to_string_pretty(&stored).map_err(|e| e.to_string())?;
    fs::write(path, raw).map_err(|e| format!("write credentials.json: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(PasswordVerifier::Hashed { salt, digest })
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: u8 = (a.len() != b.len()) as u8;
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0
}

pub fn extract_session_token(parts: &Parts) -> Option<String> {
    if let Some(auth_val) = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = auth_val.strip_prefix("Bearer ").or_else(|| auth_val.strip_prefix("bearer ")) {
            let trimmed = bearer.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    if let Some(cookie_hdr) = parts.headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            let kv = part.trim();
            if let Some((k, v)) = kv.split_once('=') {
                if k.trim() == SESSION_COOKIE_NAME {
                    let val = v.trim();
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }
    None
}

pub struct AuthUser {
    pub username: String,
    pub token: String,
}

pub trait HasAuth {
    fn auth(&self) -> &Arc<AuthManager>;
}

impl<S> FromRequestParts<S> for AuthUser
where
    S: HasAuth + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let auth = state.auth();
        if let Some(token) = extract_session_token(parts) {
            if let Some(claims) = auth.verify_token(&token) {
                return Ok(AuthUser {
                    username: claims.sub,
                    token,
                });
            }
        }
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required", "login_url": "/login"})),
        )
            .into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_credentials_and_persistence() {
        let dir = std::env::temp_dir().join(format!("nesthub_auth_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        std::env::set_var("NESTHUB_NO_PROMPT", "1");

        let mgr = AuthManager::load_or_init(
            &dir,
            DEFAULT_OPERATOR_USER.to_string(),
            DEFAULT_OPERATOR_PASS.to_string(),
            false,
            false,
            false,
        )
        .unwrap();
        assert_eq!(mgr.username(), "root");
        assert!(mgr.verify_credentials("root", "Password@1234"));
        assert!(!mgr.verify_credentials("root", "wrong"));
        assert!(dir.join(CREDENTIALS_FILE).exists());

        // Reloading from credentials.json uses stored hash
        let mgr2 = AuthManager::load_or_init(
            &dir,
            "root".to_string(),
            "ignored".to_string(),
            false,
            false,
            false,
        )
        .unwrap();
        assert!(mgr2.verify_credentials("root", "Password@1234"));

        // HMAC token roundtrip
        let tok = mgr2.issue_token("root").unwrap();
        assert_eq!(mgr2.verify_token(&tok).unwrap().sub, "root");

        let _ = fs::remove_dir_all(&dir);
    }
}
