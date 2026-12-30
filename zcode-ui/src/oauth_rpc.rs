//! Live cross-platform VQL RPC handler for the `oauth` channel (`IOAuthService`)
//! and OpenRouter OAuth PKCE HTTP callback route.
//!
//! Security & cross-platform guarantees (`#![forbid(unsafe_code)]`):
//! - Tokens are encrypted at rest with AES-256-GCM (`ring::aead`) and a per-write
//!   CSPRNG 96-bit nonce inside `<state_dir>/oauth_tokens.enc`.
//! - The 256-bit local key (`<state_dir>/.oauth_key`) is generated once via `ring::rand::SystemRandom`.
//! - On Unix/Linux VPS (`#[cfg(unix)]`), both `.oauth_key` and `oauth_tokens.enc` are chmod `0600`.
//! - Custom `Debug` redacts all secrets (`***`) so tokens never leak into logs or `/api/server-info`.
//!
//! Supported providers:
//! 1. `openrouter` — OpenRouter OAuth PKCE (`S256`) with automatic API-key persistence into `ProviderStore`
//! 2. `github` — GitHub OAuth Device Flow (`POST /login/device/code` + `pollPendingOAuth` + `GET /user`)
//! 3. `zcode-cloud` — ZCode Cloud VPS bridge backed by configured `DeviceRecord` in `Store`

use crate::provider_store::ProviderStore;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zcode_core::{DeviceStatus, DeviceStore};

const KEY_FILE: &str = ".oauth_key";
const VAULT_FILE: &str = "oauth_tokens.enc";
const OPENROUTER_AUTH_URL: &str = "https://openrouter.ai/auth";
const OPENROUTER_EXCHANGE_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
const GITHUB_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const GITHUB_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_USER_API_URL: &str = "https://api.github.com/user";
const DEFAULT_CALLBACK_BASE: &str = "http://127.0.0.1:41739";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OAuthUserInfo {
    pub id: String,
    pub username: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

impl fmt::Debug for OAuthUserInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthUserInfo")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("display_name", &self.display_name)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredOAuthSession {
    pub provider: String,
    pub user_info: OAuthUserInfo,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    pub created_at: u64,
    pub revision: String,
}

impl fmt::Debug for StoredOAuthSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredOAuthSession")
            .field("provider", &self.provider)
            .field("user_info", &self.user_info)
            .field("access_token", &"***")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("revision", &self.revision)
            .finish()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultPayload {
    #[serde(default)]
    active_provider: Option<String>,
    #[serde(default)]
    sessions: HashMap<String, StoredOAuthSession>,
}

#[derive(Clone)]
pub struct OAuthTokenVault {
    state_dir: PathBuf,
}

impl OAuthTokenVault {
    pub fn new(state_dir: PathBuf) -> Self {
        Self { state_dir }
    }

    fn key_path(&self) -> PathBuf {
        self.state_dir.join(KEY_FILE)
    }

    fn vault_path(&self) -> PathBuf {
        self.state_dir.join(VAULT_FILE)
    }

    fn ensure_key(&self) -> Result<[u8; 32], String> {
        let path = self.key_path();
        if let Ok(bytes) = fs::read(&path) {
            if bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                return Ok(key);
            }
        }
        fs::create_dir_all(&self.state_dir)
            .map_err(|e| format!("Failed to create oauth state dir: {e}"))?;
        let mut key = [0u8; 32];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| "CSPRNG failure generating OAuth vault key".to_string())?;
        write_private_file(&path, &key)?;
        Ok(key)
    }

    fn load(&self) -> VaultPayload {
        let Ok(raw) = fs::read(self.vault_path()) else {
            return VaultPayload::default();
        };
        if raw.len() <= 12 {
            return VaultPayload::default();
        }
        let Ok(key_bytes) = self.ensure_key() else {
            return VaultPayload::default();
        };
        let Ok(unbound) = UnboundKey::new(&AES_256_GCM, &key_bytes) else {
            return VaultPayload::default();
        };
        let key = LessSafeKey::new(unbound);
        let nonce_bytes: [u8; 12] = match raw[..12].try_into() {
            Ok(n) => n,
            Err(_) => return VaultPayload::default(),
        };
        let mut ciphertext = raw[12..].to_vec();
        let Ok(plain) = key.open_in_place(Nonce::assume_unique_for_key(nonce_bytes), Aad::empty(), &mut ciphertext) else {
            return VaultPayload::default();
        };
        serde_json::from_slice(plain).unwrap_or_default()
    }

    fn save(&self, payload: &VaultPayload) -> Result<(), String> {
        let key_bytes = self.ensure_key()?;
        let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
            .map_err(|_| "Failed to initialize AES-256-GCM key".to_string())?;
        let key = LessSafeKey::new(unbound);

        let mut nonce_bytes = [0u8; 12];
        SystemRandom::new()
            .fill(&mut nonce_bytes)
            .map_err(|_| "CSPRNG failure generating AES-GCM nonce".to_string())?;

        let mut in_out = serde_json::to_vec(payload)
            .map_err(|e| format!("Failed to serialize OAuth vault: {e}"))?;
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::empty(),
            &mut in_out,
        )
        .map_err(|_| "AES-256-GCM encryption failed".to_string())?;

        let mut blob = Vec::with_capacity(12 + in_out.len());
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&in_out);
        write_private_file(&self.vault_path(), &blob)
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create dir: {e}"))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed to replace {}: {e}", path.display())
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_url_token(byte_len: usize) -> Result<String, String> {
    let mut buf = vec![0u8; byte_len];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "CSPRNG failure generating OAuth token".to_string())?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    let hash = digest(&SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash.as_ref())
}

fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Clone)]
enum PendingFlowKind {
    OpenRouterPkce {
        code_verifier: String,
    },
    GitHubDevice {
        client_id: String,
        device_code: String,
        interval_secs: u64,
        next_poll_at: Instant,
    },
    InstantCompleted {
        session: StoredOAuthSession,
    },
}

#[derive(Clone)]
struct PendingOAuthFlow {
    provider: String,
    state: String,
    expires_at: Instant,
    kind: PendingFlowKind,
    completed: Option<StoredOAuthSession>,
}

pub struct OAuthManager {
    vault: OAuthTokenVault,
    client: reqwest::Client,
    pending: Mutex<Option<PendingOAuthFlow>>,
    vault_lock: Mutex<()>,
}

impl OAuthManager {
    pub fn new(state_dir: PathBuf) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("zcode-desktop/0.2.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            vault: OAuthTokenVault::new(state_dir),
            client,
            pending: Mutex::new(None),
            vault_lock: Mutex::new(()),
        }
    }

    fn callback_base() -> String {
        std::env::var("ZCODE_OAUTH_CALLBACK_BASE")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_CALLBACK_BASE.to_string())
    }

    fn read_vault(&self) -> VaultPayload {
        let _g = self.vault_lock.lock().ok();
        self.vault.load()
    }

    fn write_session(&self, session: StoredOAuthSession) -> Result<(), String> {
        let _g = self.vault_lock.lock().map_err(|_| "OAuth vault lock poisoned")?;
        let mut payload = self.vault.load();
        payload.active_provider = Some(session.provider.clone());
        payload.sessions.insert(session.provider.clone(), session);
        self.vault.save(&payload)
    }

    pub fn providers_meta() -> Value {
        json!([
            {
                "id": "openrouter",
                "displayName": "OpenRouter (OAuth PKCE)",
                "enabled": true,
                "order": 1,
            },
            {
                "id": "github",
                "displayName": "GitHub (Device Flow)",
                "enabled": true,
                "order": 2,
            },
            {
                "id": "zcode-cloud",
                "displayName": "ZCode Cloud (VPS)",
                "enabled": true,
                "order": 3,
            },
        ])
    }

    /// Safe status projection for `GET /api/oauth/status` (zero tokens exposed).
    pub fn safe_status_json(&self) -> Value {
        let payload = self.read_vault();
        let active = payload
            .active_provider
            .as_deref()
            .and_then(|id| payload.sessions.get(id));
        json!({
            "authenticated": active.is_some(),
            "activeProvider": active.map(|s| s.provider.as_str()),
            "userInfo": active.map(|s| &s.user_info),
            "providers": Self::providers_meta(),
        })
    }

    /// Handles `GET /api/oauth/openrouter/callback?code=...&state=...`.
    pub async fn complete_openrouter_callback(
        &self,
        code: &str,
        state: Option<&str>,
        providers: &Arc<ProviderStore>,
    ) -> Result<StoredOAuthSession, String> {
        let trimmed_code = code.trim();
        if trimmed_code.is_empty() {
            return Err("Missing 'code' query parameter in OpenRouter callback".to_string());
        }

        let code_verifier = {
            let guard = self
                .pending
                .lock()
                .map_err(|_| "OAuth pending lock poisoned".to_string())?;
            let flow = guard
                .as_ref()
                .filter(|f| f.provider == "openrouter" && f.expires_at > Instant::now())
                .ok_or_else(|| "No active OpenRouter OAuth PKCE flow".to_string())?;
            if let Some(st) = state.filter(|s| !s.is_empty()) {
                if st != flow.state {
                    return Err("OAuth state mismatch".to_string());
                }
            }
            match &flow.kind {
                PendingFlowKind::OpenRouterPkce { code_verifier } => code_verifier.clone(),
                _ => return Err("Active OAuth flow is not OpenRouter PKCE".to_string()),
            }
        };

        let resp = self
            .client
            .post(OPENROUTER_EXCHANGE_URL)
            .json(&json!({
                "code": trimmed_code,
                "code_verifier": code_verifier,
                "code_challenge_method": "S256",
            }))
            .send()
            .await
            .map_err(|e| format!("OpenRouter token exchange failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("OpenRouter key exchange HTTP {status}: {body}"));
        }

        let parsed: Value = resp
            .json()
            .await
            .map_err(|e| format!("Invalid OpenRouter key response: {e}"))?;
        let api_key = parsed
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "OpenRouter response did not include 'key'".to_string())?
            .to_owned();

        let user_id = parsed
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or("openrouter-user")
            .to_owned();

        // Fetch live free models (`:free` / zero pricing) from OpenRouter and register
        // both the provider and its free models immediately into ProviderStore.
        let free_models = self.fetch_openrouter_free_models(&api_key).await;
        let _ = providers.upsert_oauth_provider_with_models(
            "openrouter",
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            &api_key,
            &free_models,
        );

        let rev = format!("or-{}", now_secs());
        let session = StoredOAuthSession {
            provider: "openrouter".to_string(),
            user_info: OAuthUserInfo {
                id: user_id.clone(),
                username: user_id,
                display_name: "OpenRouter Account".to_string(),
                avatar_url: None,
            },
            access_token: api_key,
            refresh_token: None,
            created_at: now_secs(),
            revision: rev,
        };

        self.write_session(session.clone())?;
        if let Ok(mut guard) = self.pending.lock() {
            if let Some(flow) = guard.as_mut() {
                if flow.provider == "openrouter" {
                    flow.completed = Some(session.clone());
                }
            }
        }
        Ok(session)
    }

    async fn fetch_openrouter_free_models(&self, api_key: &str) -> Vec<(String, String)> {
        let fallback = || -> Vec<(String, String)> {
            vec![
                ("deepseek/deepseek-r1:free".into(), "DeepSeek R1 (Free)".into()),
                ("deepseek/deepseek-chat-v3-0324:free".into(), "DeepSeek V3 (Free)".into()),
                ("google/gemini-2.5-pro-exp-03-25:free".into(), "Gemini 2.5 Pro Exp (Free)".into()),
                ("meta-llama/llama-3.3-70b-instruct:free".into(), "Llama 3.3 70B (Free)".into()),
                ("qwen/qwen3-235b-a22b:free".into(), "Qwen3 235B (Free)".into()),
            ]
        };

        let Ok(resp) = self
            .client
            .get("https://openrouter.ai/api/v1/models")
            .bearer_auth(api_key)
            .timeout(Duration::from_secs(8))
            .send()
            .await
        else {
            return fallback();
        };
        if !resp.status().is_success() {
            return fallback();
        }
        let Ok(body) = resp.json::<Value>().await else {
            return fallback();
        };
        let Some(data) = body.get("data").and_then(Value::as_array) else {
            return fallback();
        };

        let mut free: Vec<(String, String)> = data
            .iter()
            .filter_map(|m| {
                let id = m.get("id").and_then(Value::as_str)?.trim();
                if id.is_empty() {
                    return None;
                }
                let is_free_suffix = id.ends_with(":free");
                let is_zero_price = m.pointer("/pricing/prompt").and_then(Value::as_str) == Some("0")
                    && m.pointer("/pricing/completion").and_then(Value::as_str) == Some("0");
                if !is_free_suffix && !is_zero_price {
                    return None;
                }
                let name = m
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id);
                Some((id.to_owned(), name.to_owned()))
            })
            .take(20)
            .collect();

        if free.is_empty() {
            free = fallback();
        }
        free
    }

    async fn start_provider_flow(&self, provider: &str) -> Result<Value, String> {
        let state = random_url_token(24)?;
        match provider {
            "openrouter" => {
                let verifier = random_url_token(48)?;
                let challenge = pkce_s256_challenge(&verifier);
                let callback_url = format!(
                    "{}/api/oauth/openrouter/callback?state={}",
                    Self::callback_base(),
                    url_encode_component(&state)
                );
                let authorize_url = format!(
                    "{OPENROUTER_AUTH_URL}?callback_url={}&code_challenge={}&code_challenge_method=S256",
                    url_encode_component(&callback_url),
                    url_encode_component(&challenge)
                );
                if let Ok(mut guard) = self.pending.lock() {
                    *guard = Some(PendingOAuthFlow {
                        provider: "openrouter".to_string(),
                        state: state.clone(),
                        expires_at: Instant::now() + Duration::from_secs(600),
                        kind: PendingFlowKind::OpenRouterPkce {
                            code_verifier: verifier,
                        },
                        completed: None,
                    });
                }
                Ok(json!({
                    "provider": "openrouter",
                    "authorizeUrl": authorize_url,
                    "state": state,
                }))
            }
            "github" => {
                let client_id = std::env::var("ZCODE_GITHUB_CLIENT_ID")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "Set ZCODE_GITHUB_CLIENT_ID environment variable to enable GitHub Device Flow OAuth."
                            .to_string()
                    })?;

                let resp = self
                    .client
                    .post(GITHUB_DEVICE_CODE_URL)
                    .header("Accept", "application/json")
                    .form(&[("client_id", client_id.as_str()), ("scope", "read:user repo")])
                    .send()
                    .await
                    .map_err(|e| format!("GitHub Device Flow request failed: {e}"))?;

                let body: Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("Invalid GitHub Device Flow response: {e}"))?;

                let device_code = body
                    .get("device_code")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "GitHub response missing device_code".to_string())?
                    .to_owned();
                let user_code = body
                    .get("user_code")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let verification_uri = body
                    .get("verification_uri")
                    .and_then(Value::as_str)
                    .unwrap_or("https://github.com/login/device")
                    .to_owned();
                let interval = body.get("interval").and_then(Value::as_u64).unwrap_or(5).max(5);
                let expires_in = body.get("expires_in").and_then(Value::as_u64).unwrap_or(900);

                if let Ok(mut guard) = self.pending.lock() {
                    *guard = Some(PendingOAuthFlow {
                        provider: "github".to_string(),
                        state: state.clone(),
                        expires_at: Instant::now() + Duration::from_secs(expires_in),
                        kind: PendingFlowKind::GitHubDevice {
                            client_id,
                            device_code,
                            interval_secs: interval,
                            next_poll_at: Instant::now() + Duration::from_secs(interval),
                        },
                        completed: None,
                    });
                }

                Ok(json!({
                    "provider": "github",
                    "authorizeUrl": verification_uri,
                    "state": state,
                    "userCode": user_code,
                }))
            }
            "zcode-cloud" => {
                let device = DeviceStore::open(&self.vault.state_dir)
                    .ok()
                    .and_then(|ds| {
                        let list = &ds.registry().devices;
                        list.iter()
                            .find(|d| d.status == DeviceStatus::Connected)
                            .or_else(|| list.first())
                            .cloned()
                    })
                    .ok_or_else(|| {
                        "No remote VPS device configured yet. Add your VPS in Settings → Remote Devices first."
                            .to_string()
                    })?;

                let username = if device.user.trim().is_empty() {
                    "root".to_string()
                } else {
                    device.user.clone()
                };
                let label = if device.name.trim().is_empty() {
                    device.host.clone()
                } else {
                    device.name.clone()
                };
                let rev = format!("cloud-{}", now_secs());
                let session = StoredOAuthSession {
                    provider: "zcode-cloud".to_string(),
                    user_info: OAuthUserInfo {
                        id: format!("vps:{}", device.id),
                        username,
                        display_name: format!("ZCode Cloud ({label})"),
                        avatar_url: None,
                    },
                    access_token: format!("vps-session:{}:{}", device.host, device.port),
                    refresh_token: None,
                    created_at: now_secs(),
                    revision: rev,
                };
                self.write_session(session.clone())?;
                if let Ok(mut guard) = self.pending.lock() {
                    *guard = Some(PendingOAuthFlow {
                        provider: "zcode-cloud".to_string(),
                        state: state.clone(),
                        expires_at: Instant::now() + Duration::from_secs(120),
                        kind: PendingFlowKind::InstantCompleted {
                            session: session.clone(),
                        },
                        completed: Some(session),
                    });
                }
                Ok(json!({
                    "provider": "zcode-cloud",
                    "authorizeUrl": format!("{}/api/oauth/status", Self::callback_base()),
                    "state": state,
                }))
            }
            other => Err(format!("Unsupported OAuth provider: '{other}'")),
        }
    }

    async fn poll_pending(&self, providers: &Arc<ProviderStore>) -> Result<Value, String> {
        let snapshot = {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| "OAuth pending lock poisoned".to_string())?;
            if let Some(flow) = guard.as_ref() {
                if flow.expires_at <= Instant::now() {
                    *guard = None;
                    return Ok(Value::Null);
                }
                if let Some(done) = flow.completed.clone() {
                    *guard = None;
                    return Ok(json!({
                        "kind": "session",
                        "provider": done.provider,
                        "userInfo": done.user_info,
                    }));
                }
                Some(flow.clone())
            } else {
                None
            }
        };

        let Some(flow) = snapshot else {
            return Ok(Value::Null);
        };

        match flow.kind {
            PendingFlowKind::OpenRouterPkce { .. } => Ok(Value::Null),
            PendingFlowKind::InstantCompleted { session } => {
                if let Ok(mut guard) = self.pending.lock() {
                    *guard = None;
                }
                Ok(json!({
                    "kind": "session",
                    "provider": session.provider,
                    "userInfo": session.user_info,
                }))
            }
            PendingFlowKind::GitHubDevice {
                client_id,
                device_code,
                interval_secs,
                next_poll_at,
            } => {
                if Instant::now() < next_poll_at {
                    return Ok(Value::Null);
                }
                let resp = self
                    .client
                    .post(GITHUB_ACCESS_TOKEN_URL)
                    .header("Accept", "application/json")
                    .form(&[
                        ("client_id", client_id.as_str()),
                        ("device_code", device_code.as_str()),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ])
                    .send()
                    .await
                    .map_err(|e| format!("GitHub token poll failed: {e}"))?;

                let body: Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("Invalid GitHub poll JSON: {e}"))?;

                if let Some(err) = body.get("error").and_then(Value::as_str) {
                    let bump = if err == "slow_down" { 5 } else { 0 };
                    if err == "authorization_pending" || err == "slow_down" {
                        if let Ok(mut guard) = self.pending.lock() {
                            if let Some(f) = guard.as_mut() {
                                if let PendingFlowKind::GitHubDevice {
                                    interval_secs: iv,
                                    next_poll_at: np,
                                    ..
                                } = &mut f.kind
                                {
                                    *iv = interval_secs + bump;
                                    *np = Instant::now() + Duration::from_secs(*iv);
                                }
                            }
                        }
                        return Ok(Value::Null);
                    }
                    if let Ok(mut guard) = self.pending.lock() {
                        *guard = None;
                    }
                    return Err(format!("GitHub OAuth error: {err}"));
                }

                let access_token = body
                    .get("access_token")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "GitHub response missing access_token".to_string())?
                    .to_owned();

                let user_resp = self
                    .client
                    .get(GITHUB_USER_API_URL)
                    .bearer_auth(&access_token)
                    .header("Accept", "application/vnd.github+json")
                    .send()
                    .await
                    .map_err(|e| format!("Failed to fetch GitHub user profile: {e}"))?;
                let user_json: Value = user_resp.json().await.unwrap_or(Value::Null);
                let login = user_json
                    .get("login")
                    .and_then(Value::as_str)
                    .unwrap_or("github-user")
                    .to_owned();
                let display_name = user_json
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&login)
                    .to_owned();
                let id = user_json
                    .get("id")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| login.clone());
                let avatar_url = user_json
                    .get("avatar_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                // Register GitHub Models (free tier) immediately into ProviderStore
                let gh_free = vec![
                    ("openai/gpt-4o-mini".into(), "GPT-4o mini (GitHub Free)".into()),
                    ("deepseek/DeepSeek-R1".into(), "DeepSeek R1 (GitHub Free)".into()),
                    ("meta/Llama-3.3-70B-Instruct".into(), "Llama 3.3 70B (GitHub Free)".into()),
                ];
                let _ = providers.upsert_oauth_provider_with_models(
                    "github-models",
                    "GitHub Models (Free)",
                    "https://models.github.ai/inference",
                    &access_token,
                    &gh_free,
                );

                let session = StoredOAuthSession {
                    provider: "github".to_string(),
                    user_info: OAuthUserInfo {
                        id,
                        username: login,
                        display_name,
                        avatar_url,
                    },
                    access_token,
                    refresh_token: None,
                    created_at: now_secs(),
                    revision: format!("gh-{}", now_secs()),
                };
                self.write_session(session.clone())?;
                if let Ok(mut guard) = self.pending.lock() {
                    *guard = None;
                }
                Ok(json!({
                    "kind": "session",
                    "provider": session.provider,
                    "userInfo": session.user_info,
                }))
            }
        }
    }

    /// Dispatches all `oauth` VQL RPC calls.
    /// Returns `Ok((response_payload, session_changed))`.
    pub async fn dispatch(
        &self,
        method: &str,
        arg: &Value,
        providers: &Arc<ProviderStore>,
    ) -> Result<(Value, bool), String> {
        let arg0 = arg.as_array().and_then(|a| a.first()).unwrap_or(arg);
        match method {
            "getProviders" => Ok((Self::providers_meta(), false)),
            "getActiveProvider" => {
                let active = self.read_vault().active_provider;
                Ok((json!(active), false))
            }
            "restoreCachedSessionState" => {
                let payload = self.read_vault();
                if let Some(sess) = payload
                    .active_provider
                    .as_deref()
                    .and_then(|id| payload.sessions.get(id))
                {
                    Ok((
                        json!({
                            "status": "authenticated",
                            "userInfo": sess.user_info,
                        }),
                        false,
                    ))
                } else {
                    Ok((json!({ "status": "signed-out" }), false))
                }
            }
            "restoreSession" | "whoami" => {
                let payload = self.read_vault();
                let user = payload
                    .active_provider
                    .as_deref()
                    .and_then(|id| payload.sessions.get(id))
                    .map(|s| json!(s.user_info))
                    .unwrap_or(Value::Null);
                Ok((user, false))
            }
            "isAuthenticated" => {
                let payload = self.read_vault();
                let ok = payload
                    .active_provider
                    .as_deref()
                    .is_some_and(|id| payload.sessions.contains_key(id));
                Ok((json!(ok), false))
            }
            "getState" | "getStatus" => Ok((self.safe_status_json(), false)),
            "getAccountAvailability" => {
                let payload = self.read_vault();
                let active = payload
                    .active_provider
                    .as_deref()
                    .and_then(|id| payload.sessions.get(id));
                Ok((
                    json!({
                        "loginProvider": active.map(|s| s.provider.as_str()),
                        "userId": active.map(|s| s.user_info.id.as_str()),
                        "sessionRevision": active.map(|s| s.revision.as_str()),
                        "families": [],
                    }),
                    false,
                ))
            }
            "startOAuth" | "startOAuthWithPolling" => {
                let provider = arg0
                    .as_str()
                    .or_else(|| arg0.get("provider").and_then(Value::as_str))
                    .unwrap_or("openrouter");
                let res = self.start_provider_flow(provider).await?;
                let changed = provider == "zcode-cloud";
                Ok((res, changed))
            }
            "pollPendingOAuth" => {
                let res = self.poll_pending(providers).await?;
                let changed = !res.is_null();
                Ok((res, changed))
            }
            "handleCallback" => {
                let raw_url = arg0.as_str().unwrap_or_default();
                if let Some(query) = raw_url.split_once('?').map(|(_, q)| q) {
                    let mut code = None;
                    let mut state = None;
                    for pair in query.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            if k == "code" {
                                code = Some(v.to_string());
                            } else if k == "state" {
                                state = Some(v.to_string());
                            }
                        }
                    }
                    if let Some(c) = code {
                        let sess = self
                            .complete_openrouter_callback(&c, state.as_deref(), providers)
                            .await?;
                        return Ok((
                            json!({
                                "kind": "session",
                                "provider": sess.provider,
                                "userInfo": sess.user_info,
                            }),
                            true,
                        ));
                    }
                }
                Ok((Value::Null, false))
            }
            "cancelPending" => {
                if let Ok(mut guard) = self.pending.lock() {
                    *guard = None;
                }
                Ok((Value::Null, false))
            }
            "refreshToken" => Ok((Value::Null, false)),
            "logout" => {
                let target = arg0
                    .as_str()
                    .or_else(|| arg0.get("provider").and_then(Value::as_str))
                    .map(str::to_owned);
                let _g = self
                    .vault_lock
                    .lock()
                    .map_err(|_| "OAuth vault lock poisoned".to_string())?;
                let mut payload = self.vault.load();
                let remove_key = target.or_else(|| payload.active_provider.clone());
                if let Some(k) = remove_key {
                    payload.sessions.remove(&k);
                    if payload.active_provider.as_deref() == Some(k.as_str()) {
                        payload.active_provider = payload.sessions.keys().next().cloned();
                    }
                    self.vault.save(&payload)?;
                }
                Ok((Value::Null, true))
            }
            "logoutAll" => {
                if let Ok(mut guard) = self.pending.lock() {
                    *guard = None;
                }
                let _g = self
                    .vault_lock
                    .lock()
                    .map_err(|_| "OAuth vault lock poisoned".to_string())?;
                self.vault.save(&VaultPayload::default())?;
                Ok((Value::Null, true))
            }
            _ => Ok((Value::Null, false)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc7636_s256() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_s256_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn aes_gcm_token_vault_roundtrip_and_masks_debug() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault = OAuthTokenVault::new(dir.path().to_path_buf());
        let sess = StoredOAuthSession {
            provider: "openrouter".into(),
            user_info: OAuthUserInfo {
                id: "u-1".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                avatar_url: None,
            },
            access_token: "sk-or-v1-super-secret-token".into(),
            refresh_token: Some("rt-secret".into()),
            created_at: 12345,
            revision: "or-1".into(),
        };

        let debug_out = format!("{sess:?}");
        assert!(!debug_out.contains("super-secret-token"));
        assert!(!debug_out.contains("rt-secret"));
        assert!(debug_out.contains("***"));

        let mut payload = VaultPayload {
            active_provider: Some("openrouter".into()),
            sessions: HashMap::new(),
        };
        payload.sessions.insert("openrouter".into(), sess.clone());
        vault.save(&payload).expect("save encrypted vault");

        let raw_disk = fs::read(dir.path().join(VAULT_FILE)).expect("read ciphertext");
        assert!(!String::from_utf8_lossy(&raw_disk).contains("super-secret-token"));

        let loaded = vault.load();
        assert_eq!(loaded.active_provider.as_deref(), Some("openrouter"));
        assert_eq!(
            loaded.sessions["openrouter"].access_token,
            "sk-or-v1-super-secret-token"
        );
    }

    #[tokio::test]
    async fn zcode_cloud_login_restore_and_logout_lifecycle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ds = DeviceStore::open(dir.path()).expect("open device store");
        ds.upsert(zcode_core::DeviceRecord {
            id: "vps-1".into(),
            name: "Germany VPS".into(),
            transport: zcode_core::DeviceTransport::Ssh,
            host: "142.132.220.240".into(),
            port: 25890,
            user: "root".into(),
            identity_file: String::new(),
            default_dir: "/root".into(),
            status: DeviceStatus::Connected,
            remote_info: "Linux".into(),
            last_error: String::new(),
            last_online: 100,
            cli_installed: true,
            cli_version: "0.2.0".into(),
            logs: Vec::new(),
        })
        .expect("upsert device");

        let providers = Arc::new(ProviderStore::open(dir.path(), dir.path()).expect("providers"));
        let mgr = OAuthManager::new(dir.path().to_path_buf());

        let (start_res, changed) = mgr
            .dispatch("startOAuthWithPolling", &json!(["zcode-cloud"]), &providers)
            .await
            .expect("start zcode-cloud");
        assert!(changed);
        assert_eq!(start_res["provider"], "zcode-cloud");

        let (poll_res, poll_changed) = mgr
            .dispatch("pollPendingOAuth", &json!([]), &providers)
            .await
            .expect("poll");
        assert!(poll_changed);
        assert_eq!(poll_res["kind"], "session");
        assert_eq!(poll_res["userInfo"]["username"], "root");

        let (cached, _) = mgr
            .dispatch("restoreCachedSessionState", &json!([]), &providers)
            .await
            .expect("restore");
        assert_eq!(cached["status"], "authenticated");

        let (_, logged_out) = mgr
            .dispatch("logout", &json!(["zcode-cloud"]), &providers)
            .await
            .expect("logout");
        assert!(logged_out);

        let (after, _) = mgr
            .dispatch("restoreCachedSessionState", &json!([]), &providers)
            .await
            .expect("restore after logout");
        assert_eq!(after["status"], "signed-out");
    }
}
