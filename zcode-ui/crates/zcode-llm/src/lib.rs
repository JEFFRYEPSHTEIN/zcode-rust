#![forbid(unsafe_code)]

use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use thiserror::Error;
use zcode_core::{ApiFormat, Effort, ProviderProfile, TokenUsage};

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Provider returned HTTP {status}: {body}")]
    ApiStatus {
        status: u16,
        body: String,
        retry_after: Option<u64>,
    },
    #[error("Provider stream ended without a final event")]
    Interrupted,
    #[error("Invalid provider configuration: {0}")]
    Config(String),
    #[error("Malformed SSE or JSON response: {0}")]
    Parse(String),
    #[error("Request cancelled")]
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ContentPart {
    Text(String),
    ImageBase64 {
        media_type: String,
        data: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ContentPart>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn user_with_parts(content: impl Into<String>, parts: Vec<ContentPart>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            parts,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            parts: Vec::new(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            content: output.into(),
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
        }
    }
}

pub fn serialize_openai_user_content(m: &ChatMessage, model: &str) -> Value {
    let has_images = m
        .parts
        .iter()
        .any(|p| matches!(p, ContentPart::ImageBase64 { .. }));
    if !has_images {
        return Value::String(m.content.clone());
    }
    let model_lc = model.to_ascii_lowercase();
    if model_lc.contains("deepseek-reasoner") || model_lc.contains("deepseek-r1") {
        let mut fallback = m.content.clone();
        for p in &m.parts {
            if let ContentPart::ImageBase64 { media_type, .. } = p {
                fallback.push_str(&format!(
                    "\n[Вложено изображение ({media_type}), модель не поддерживает vision]"
                ));
            }
        }
        return Value::String(fallback);
    }
    let mut blocks = Vec::new();
    if !m.content.is_empty() {
        blocks.push(json!({ "type": "text", "text": m.content }));
    }
    for p in &m.parts {
        match p {
            ContentPart::Text(t) if !t.is_empty() => {
                blocks.push(json!({ "type": "text", "text": t }));
            }
            ContentPart::ImageBase64 { media_type, data } => {
                blocks.push(json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{media_type};base64,{data}") }
                }));
            }
            _ => {}
        }
    }
    Value::Array(blocks)
}

pub fn serialize_anthropic_user_content(m: &ChatMessage) -> Value {
    let has_images = m
        .parts
        .iter()
        .any(|p| matches!(p, ContentPart::ImageBase64 { .. }));
    if !has_images {
        return Value::String(m.content.clone());
    }
    let mut blocks = Vec::new();
    if !m.content.is_empty() {
        blocks.push(json!({ "type": "text", "text": m.content }));
    }
    for p in &m.parts {
        match p {
            ContentPart::Text(t) if !t.is_empty() => {
                blocks.push(json!({ "type": "text", "text": t }));
            }
            ContentPart::ImageBase64 { media_type, data } => {
                blocks.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": data,
                    }
                }));
            }
            _ => {}
        }
    }
    Value::Array(blocks)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LlmDelta {
    Text(String),
    Reasoning(String),
    ToolCallStart { id: String, name: String },
    Usage(TokenUsage),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LlmResponse {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
    pub finish_reason: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoltState {
    Unchecked,
    Checking,
    Fast,
    Normal,
    Cooldown,
    Dead,
}

impl BoltState {
    pub fn from_ttft_ms(ttft_ms: u64) -> Self {
        match ttft_ms {
            0..=399 => Self::Fast,
            400..=1000 => Self::Normal,
            _ => Self::Cooldown,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeySlotProbeResult {
    pub slot_id: String,
    pub label: String,
    pub key_mask: String,
    pub bolt: BoltState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    pub status_code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ConnectionCheck {
    pub ok: bool,
    pub status: u16,
    pub latency_ms: u64,
    pub models: Vec<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub bolt: BoltState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_results: Vec<KeySlotProbeResult>,
    pub active_keys_count: usize,
    pub total_keys_count: usize,
}

fn mask_probe_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.is_empty() {
        String::new()
    } else if chars.len() > 8 {
        let prefix: String = chars[..4].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("{prefix}...{suffix}")
    } else {
        "***".to_string()
    }
}

fn retry_delay(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers.get("Retry-After")?.to_str().ok()?.trim();
    value.parse().ok().or_else(|| {
        let until = httpdate::parse_http_date(value).ok()?;
        Some(
            until
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default()
                .as_secs()
                .saturating_add(1),
        )
    })
}

fn check_stream_event(v: &Value, retry_after: Option<u64>) -> Result<(), LlmError> {
    let kind = v["type"].as_str().unwrap_or_default();
    if v["error"].is_null() && !matches!(kind, "error" | "response.failed" | "response.incomplete")
    {
        return Ok(());
    }
    let error = if !v["error"].is_null() {
        &v["error"]
    } else {
        v.pointer("/response/error").unwrap_or(v)
    };
    let body = error.to_string().to_ascii_lowercase();
    let status = if body.contains("429")
        || body.contains("rate_limit")
        || body.contains("rate limit")
        || body.contains("too many requests")
    {
        429
    } else if body.contains("timeout") {
        408
    } else {
        502
    };
    Err(LlmError::ApiStatus {
        status,
        body: "Upstream rejected the stream".into(),
        retry_after: error["retry_after"].as_u64().or(retry_after),
    })
}

/// Inspects a single SSE `data:` payload for genuine inference start or hidden
/// HTTP 200 upstream proxy errors (`{"error": ...}` / `{"type": "error"}`).
fn inspect_probe_sse_data(format: ApiFormat, raw_data: &str) -> Result<bool, String> {
    let trimmed = raw_data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(false);
    }
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
        return Ok(false);
    };
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("Upstream stream error");
        return Err(msg.chars().take(240).collect());
    }
    if matches!(
        v.get("type").and_then(Value::as_str),
        Some("error" | "response.failed")
    ) {
        let msg = v
            .pointer("/error/message")
            .or_else(|| v.pointer("/response/error/message"))
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Upstream stream error event");
        return Err(msg.chars().take(240).collect());
    }
    match format {
        ApiFormat::OpenAiChat => {
            if let Some(choice) = v.pointer("/choices/0") {
                if let Some(delta) = choice.get("delta") {
                    let has_content = delta
                        .get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let has_reasoning = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let has_tools = delta
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    if has_content || has_reasoning || has_tools {
                        return Ok(true);
                    }
                }
                if choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ApiFormat::AnthropicMessages => Ok(matches!(
            v.get("type").and_then(Value::as_str),
            Some("content_block_start" | "content_block_delta" | "message_delta")
        )),
        ApiFormat::OpenAiResponses => Ok(matches!(
            v.get("type").and_then(Value::as_str),
            Some(
                "response.output_text.delta"
                    | "response.reasoning_summary_text.delta"
                    | "response.output_item.added"
                    | "response.completed"
            )
        )),
    }
}

fn extract_error_message(body: &str, status: u16) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
            .or_else(|| val.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return msg.chars().take(240).collect();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        trimmed.chars().take(240).collect()
    }
}

fn classify_http_error(status: u16, body: &str) -> &'static str {
    let lower = body.to_ascii_lowercase();
    match status {
        401 | 403 => "auth-failed",
        429 => "rate-limited",
        404 => "model-not-found",
        400 if lower.contains("model")
            && (lower.contains("not found")
                || lower.contains("does not exist")
                || lower.contains("unknown")
                || lower.contains("invalid")) =>
        {
            "model-not-found"
        }
        500..=599 => "provider-unavailable",
        _ => "connection-failed",
    }
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "network-error"
    } else {
        "connection-failed"
    }
}

#[derive(Clone)]
pub struct LlmClient {
    http: Client,
}

impl Default for LlmClient {
    fn default() -> Self {
        Self::new()
    }
}

impl LlmClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .tcp_nodelay(true)
            .user_agent("ZCode-Rust/0.2")
            .build()
            .expect("reqwest rustls client");
        Self { http }
    }

    pub async fn test_connection(&self, provider: &ProviderProfile) -> ConnectionCheck {
        self.test_connection_inner(provider, true).await
    }

    async fn test_connection_inner(
        &self,
        provider: &ProviderProfile,
        allow_model_fallback: bool,
    ) -> ConnectionCheck {
        let base = provider.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return ConnectionCheck {
                ok: false,
                status: 0,
                latency_ms: 0,
                models: Vec::new(),
                message: "Provider base URL is empty".into(),
                error_code: Some("provider-unavailable".into()),
                bolt: BoltState::Dead,
                ttft_ms: None,
                retry_after_secs: None,
                key_results: Vec::new(),
                active_keys_count: 0,
                total_keys_count: 0,
            };
        }

        let mut slots: Vec<(String, String, String)> = provider
            .key_pool
            .iter()
            .filter(|s| s.enabled && !s.api_key.trim().is_empty())
            .map(|s| (s.id.clone(), s.label.clone(), s.api_key.trim().to_string()))
            .collect();
        if slots.is_empty() {
            slots.push((
                "primary".to_string(),
                "Primary".to_string(),
                provider.api_key.trim().to_string(),
            ));
        }

        let total_keys = slots.len();
        let futs = slots.into_iter().map(|(slot_id, label, api_key)| {
            let client = self.clone();
            let base_owned = base.to_string();
            let format = provider.format;
            async move {
                client
                    .probe_single_key_site(&base_owned, format, &slot_id, &label, &api_key)
                    .await
            }
        });
        let raw_results: Vec<(KeySlotProbeResult, Vec<String>)> =
            futures_util::future::join_all(futs).await;

        let mut discovered_models: Vec<String> = Vec::new();
        let mut key_results: Vec<KeySlotProbeResult> = Vec::with_capacity(raw_results.len());
        for (res, models) in raw_results {
            if discovered_models.is_empty() && !models.is_empty() {
                discovered_models = models;
            }
            key_results.push(res);
        }

        let active_results: Vec<&KeySlotProbeResult> = key_results
            .iter()
            .filter(|r| r.error.is_none() && r.ttft_ms.is_some())
            .collect();
        let active_keys_count = active_results.len();

        if let Some(best) = active_results
            .iter()
            .min_by_key(|r| r.ttft_ms.unwrap_or(u64::MAX))
        {
            let elapsed = best.ttft_ms.unwrap_or(0);
            return ConnectionCheck {
                ok: true,
                status: best.status_code,
                latency_ms: elapsed,
                models: discovered_models,
                message: "OK".into(),
                error_code: None,
                bolt: best.bolt,
                ttft_ms: Some(elapsed),
                retry_after_secs: None,
                key_results,
                active_keys_count,
                total_keys_count: total_keys,
            };
        }

        // If the site does not expose GET /models (404/405), fall back to the first configured model.
        if allow_model_fallback
            && key_results
                .iter()
                .all(|r| matches!(r.status_code, 404 | 405))
            && let Some(first_model) = provider
                .models
                .iter()
                .map(|m| m.trim())
                .find(|m| !m.is_empty())
        {
            return Box::pin(self.test_model_connectivity(provider, first_model)).await;
        }

        let rep = key_results
            .iter()
            .find(|r| r.bolt == BoltState::Cooldown)
            .or_else(|| key_results.first());
        let (status, bolt, retry_after_secs, message, error_code) = match rep {
            Some(r) => (
                r.status_code,
                r.bolt,
                r.retry_after_secs,
                r.error
                    .clone()
                    .unwrap_or_else(|| "Connection failed".into()),
                r.error_code
                    .clone()
                    .or_else(|| Some("connection-failed".into())),
            ),
            None => (
                0,
                BoltState::Dead,
                None,
                "No API keys configured".into(),
                Some("auth-failed".into()),
            ),
        };
        ConnectionCheck {
            ok: false,
            status,
            latency_ms: 0,
            models: Vec::new(),
            message,
            error_code,
            bolt,
            ttft_ms: None,
            retry_after_secs,
            key_results,
            active_keys_count: 0,
            total_keys_count: total_keys,
        }
    }

    async fn probe_single_key_site(
        &self,
        base: &str,
        format: ApiFormat,
        slot_id: &str,
        label: &str,
        api_key: &str,
    ) -> (KeySlotProbeResult, Vec<String>) {
        let key_mask = mask_probe_key(api_key);
        let url = match format {
            ApiFormat::AnthropicMessages => {
                if base.ends_with("/v1") {
                    format!("{base}/models")
                } else {
                    format!("{base}/v1/models")
                }
            }
            ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => format!("{base}/models"),
        };

        let mut req = self.http.get(&url).timeout(Duration::from_secs(12));
        if !api_key.is_empty() {
            match format {
                ApiFormat::AnthropicMessages => {
                    req = req
                        .header("x-api-key", api_key)
                        .header("anthropic-version", "2023-06-01");
                }
                ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => {
                    req = req.bearer_auth(api_key);
                }
            }
        }

        let started = Instant::now();
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let ok = resp.status().is_success();
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok());
                let body = resp.text().await.unwrap_or_default();
                let elapsed = started.elapsed().as_millis() as u64;
                let mut models = Vec::new();
                if ok
                    && let Ok(val) = serde_json::from_str::<Value>(&body)
                    && let Some(arr) = val.get("data").and_then(Value::as_array)
                {
                    for item in arr.iter().take(100) {
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            models.push(id.to_string());
                        }
                    }
                }
                let res = if ok {
                    KeySlotProbeResult {
                        slot_id: slot_id.to_string(),
                        label: label.to_string(),
                        key_mask,
                        bolt: BoltState::from_ttft_ms(elapsed),
                        ttft_ms: Some(elapsed),
                        status_code: status,
                        retry_after_secs: None,
                        error: None,
                        error_code: None,
                    }
                } else {
                    let is_429 = status == 429;
                    KeySlotProbeResult {
                        slot_id: slot_id.to_string(),
                        label: label.to_string(),
                        key_mask,
                        bolt: if is_429 {
                            BoltState::Cooldown
                        } else {
                            BoltState::Dead
                        },
                        ttft_ms: None,
                        status_code: status,
                        retry_after_secs: if is_429 {
                            Some(retry_after.unwrap_or(45))
                        } else {
                            None
                        },
                        error: Some(extract_error_message(&body, status)),
                        error_code: Some(classify_http_error(status, &body).into()),
                    }
                };
                (res, models)
            }
            Err(e) => (
                KeySlotProbeResult {
                    slot_id: slot_id.to_string(),
                    label: label.to_string(),
                    key_mask,
                    bolt: BoltState::Dead,
                    ttft_ms: None,
                    status_code: 0,
                    retry_after_secs: None,
                    error: Some(e.to_string()),
                    error_code: Some(classify_reqwest_error(&e).into()),
                },
                Vec::new(),
            ),
        }
    }

    /// Probes real model reachability and honest TTFT via streaming SSE across all
    /// configured keys in `provider.key_pool` (in parallel) or primary `provider.api_key`.
    /// Aborts the stream immediately after the first genuine token delta to save tokens.
    pub async fn test_model_connectivity(
        &self,
        provider: &ProviderProfile,
        model_id: &str,
    ) -> ConnectionCheck {
        let base = provider.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return ConnectionCheck {
                ok: false,
                status: 0,
                latency_ms: 0,
                models: Vec::new(),
                message: "Provider base URL is empty".into(),
                error_code: Some("provider-unavailable".into()),
                bolt: BoltState::Dead,
                ttft_ms: None,
                retry_after_secs: None,
                key_results: Vec::new(),
                active_keys_count: 0,
                total_keys_count: 0,
            };
        }
        let model = model_id.trim();
        if model.is_empty() {
            return self.test_connection(provider).await;
        }

        // Collect all enabled keys: prefer explicit key_pool slots, fall back to primary api_key.
        let mut slots: Vec<(String, String, String)> = provider
            .key_pool
            .iter()
            .filter(|s| s.enabled && !s.api_key.trim().is_empty())
            .map(|s| (s.id.clone(), s.label.clone(), s.api_key.trim().to_string()))
            .collect();
        if slots.is_empty() {
            slots.push((
                "primary".to_string(),
                "Primary".to_string(),
                provider.api_key.trim().to_string(),
            ));
        }

        let total_keys = slots.len();
        let futs = slots.into_iter().map(|(slot_id, label, api_key)| {
            let client = self.clone();
            let base_owned = base.to_string();
            let model_owned = model.to_string();
            let format = provider.format;
            async move {
                client
                    .probe_single_key_ttft(
                        &base_owned,
                        format,
                        &slot_id,
                        &label,
                        &api_key,
                        &model_owned,
                    )
                    .await
            }
        });
        let key_results: Vec<KeySlotProbeResult> = futures_util::future::join_all(futs).await;

        let active_results: Vec<&KeySlotProbeResult> = key_results
            .iter()
            .filter(|r| r.error.is_none() && r.ttft_ms.is_some())
            .collect();
        let active_keys_count = active_results.len();

        if let Some(best) = active_results
            .iter()
            .min_by_key(|r| r.ttft_ms.unwrap_or(u64::MAX))
        {
            let ttft = best.ttft_ms.unwrap_or(0);
            return ConnectionCheck {
                ok: true,
                status: best.status_code,
                latency_ms: ttft,
                models: vec![model.to_string()],
                message: "OK".into(),
                error_code: None,
                bolt: best.bolt,
                ttft_ms: Some(ttft),
                retry_after_secs: None,
                key_results,
                active_keys_count,
                total_keys_count: total_keys,
            };
        }

        // Fallback to GET /models only when completion path itself returned 404/405 without mentioning missing model.
        if let Some(first) = key_results.first() {
            if matches!(first.status_code, 404 | 405)
                && !first
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .contains("model")
            {
                let fallback = self.test_connection_inner(provider, false).await;
                if fallback.ok {
                    return ConnectionCheck {
                        ok: true,
                        status: fallback.status,
                        latency_ms: fallback.latency_ms,
                        models: fallback.models,
                        message: "OK".into(),
                        error_code: None,
                        bolt: BoltState::from_ttft_ms(fallback.latency_ms),
                        ttft_ms: Some(fallback.latency_ms),
                        retry_after_secs: None,
                        key_results,
                        active_keys_count: 1,
                        total_keys_count: total_keys,
                    };
                }
            }
        }

        // All keys failed or cooling down — pick most informative status (Cooldown over Dead).
        let rep = key_results
            .iter()
            .find(|r| r.bolt == BoltState::Cooldown)
            .or_else(|| key_results.first());
        let (status, bolt, retry_after_secs, message, error_code) = match rep {
            Some(r) => (
                r.status_code,
                r.bolt,
                r.retry_after_secs,
                r.error
                    .clone()
                    .unwrap_or_else(|| "Connection failed".into()),
                r.error_code
                    .clone()
                    .or_else(|| Some("connection-failed".into())),
            ),
            None => (
                0,
                BoltState::Dead,
                None,
                "No API keys configured".into(),
                Some("auth-failed".into()),
            ),
        };
        ConnectionCheck {
            ok: false,
            status,
            latency_ms: 0,
            models: Vec::new(),
            message,
            error_code,
            bolt,
            ttft_ms: None,
            retry_after_secs,
            key_results,
            active_keys_count: 0,
            total_keys_count: total_keys,
        }
    }

    async fn probe_single_key_ttft(
        &self,
        base: &str,
        format: ApiFormat,
        slot_id: &str,
        label: &str,
        api_key: &str,
        model: &str,
    ) -> KeySlotProbeResult {
        let key_mask = mask_probe_key(api_key);
        let url = match format {
            ApiFormat::AnthropicMessages => {
                if base.ends_with("/v1") {
                    format!("{base}/messages")
                } else {
                    format!("{base}/v1/messages")
                }
            }
            ApiFormat::OpenAiResponses => format!("{base}/responses"),
            ApiFormat::OpenAiChat => format!("{base}/chat/completions"),
        };

        let make_payload = |use_max_completion: bool| match format {
            ApiFormat::AnthropicMessages => json!({
                "model": model,
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 16,
                "stream": true,
            }),
            ApiFormat::OpenAiResponses => json!({
                "model": model,
                "input": "ping",
                "max_output_tokens": 16,
                "stream": true,
            }),
            ApiFormat::OpenAiChat => {
                if use_max_completion {
                    json!({
                        "model": model,
                        "messages": [{ "role": "user", "content": "ping" }],
                        "max_completion_tokens": 64,
                        "stream": true,
                    })
                } else {
                    json!({
                        "model": model,
                        "messages": [{ "role": "user", "content": "ping" }],
                        "max_tokens": 4,
                        "temperature": 0,
                        "stream": true,
                    })
                }
            }
        };

        let send_probe = |body_val: &Value| {
            let mut req = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(15))
                .json(body_val);
            if !api_key.is_empty() {
                match format {
                    ApiFormat::AnthropicMessages => {
                        req = req
                            .header("x-api-key", api_key)
                            .header("anthropic-version", "2023-06-01");
                    }
                    ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => {
                        req = req.bearer_auth(api_key);
                    }
                }
            }
            req.send()
        };

        let mut started = Instant::now();
        let mut resp = match send_probe(&make_payload(false)).await {
            Ok(r) => r,
            Err(e) => {
                return KeySlotProbeResult {
                    slot_id: slot_id.to_string(),
                    label: label.to_string(),
                    key_mask,
                    bolt: BoltState::Dead,
                    ttft_ms: None,
                    status_code: 0,
                    retry_after_secs: None,
                    error: Some(e.to_string()),
                    error_code: Some(classify_reqwest_error(&e).into()),
                };
            }
        };

        // Handle non-2xx HTTP status (with one automatic retry for max_completion_tokens).
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let body = resp.text().await.unwrap_or_default();

            if status == 400
                && matches!(format, ApiFormat::OpenAiChat)
                && body.to_ascii_lowercase().contains("max_completion_tokens")
            {
                started = Instant::now();
                match send_probe(&make_payload(true)).await {
                    Ok(r2) if r2.status().is_success() => {
                        resp = r2;
                    }
                    Ok(r2) => {
                        let s2 = r2.status().as_u16();
                        let b2 = r2.text().await.unwrap_or_default();
                        let is_429 = s2 == 429;
                        return KeySlotProbeResult {
                            slot_id: slot_id.to_string(),
                            label: label.to_string(),
                            key_mask,
                            bolt: if is_429 {
                                BoltState::Cooldown
                            } else {
                                BoltState::Dead
                            },
                            ttft_ms: None,
                            status_code: s2,
                            retry_after_secs: if is_429 {
                                Some(retry_after.unwrap_or(45))
                            } else {
                                None
                            },
                            error: Some(extract_error_message(&b2, s2)),
                            error_code: Some(classify_http_error(s2, &b2).into()),
                        };
                    }
                    Err(e) => {
                        return KeySlotProbeResult {
                            slot_id: slot_id.to_string(),
                            label: label.to_string(),
                            key_mask,
                            bolt: BoltState::Dead,
                            ttft_ms: None,
                            status_code: 0,
                            retry_after_secs: None,
                            error: Some(e.to_string()),
                            error_code: Some(classify_reqwest_error(&e).into()),
                        };
                    }
                }
            } else {
                let is_429 = status == 429;
                return KeySlotProbeResult {
                    slot_id: slot_id.to_string(),
                    label: label.to_string(),
                    key_mask,
                    bolt: if is_429 {
                        BoltState::Cooldown
                    } else {
                        BoltState::Dead
                    },
                    ttft_ms: None,
                    status_code: status,
                    retry_after_secs: if is_429 {
                        Some(retry_after.unwrap_or(45))
                    } else {
                        None
                    },
                    error: Some(extract_error_message(&body, status)),
                    error_code: Some(classify_http_error(status, &body).into()),
                };
            }
        }

        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        // Read stream with a strict 12s ceiling so a stalled HTTP 200 SSE stream never hangs.
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut raw_body = String::new();
        let mut got_real_token = false;
        let mut in_stream_error: Option<String> = None;

        let stream_wait = tokio::time::timeout(Duration::from_secs(12), async {
            while let Some(chunk_res) = stream.next().await {
                let Ok(bytes) = chunk_res else {
                    break;
                };
                let text = String::from_utf8_lossy(&bytes);
                if raw_body.len() < 4096 {
                    raw_body.push_str(&text);
                }
                buf.push_str(&text);

                while let Some(nl) = buf.find('\n') {
                    let line = buf[..nl].trim().to_string();
                    buf.drain(..=nl);
                    if line.is_empty() || line.starts_with(':') || line.starts_with("event:") {
                        continue;
                    }
                    if let Some(data_str) = line.strip_prefix("data:") {
                        match inspect_probe_sse_data(format, data_str) {
                            Ok(true) => {
                                got_real_token = true;
                                return;
                            }
                            Ok(false) => continue,
                            Err(msg) => {
                                in_stream_error = Some(msg);
                                return;
                            }
                        }
                    }
                }
            }
        })
        .await;

        // Explicitly drop stream immediately so TCP aborts generation right after first delta.
        drop(stream);

        if stream_wait.is_err() {
            return KeySlotProbeResult {
                slot_id: slot_id.to_string(),
                label: label.to_string(),
                key_mask,
                bolt: BoltState::Dead,
                ttft_ms: None,
                status_code: status,
                retry_after_secs: None,
                error: Some("Timed out waiting for first token delta".into()),
                error_code: Some("timeout".into()),
            };
        }

        if let Some(err_msg) = in_stream_error {
            return KeySlotProbeResult {
                slot_id: slot_id.to_string(),
                label: label.to_string(),
                key_mask,
                bolt: BoltState::Dead,
                ttft_ms: None,
                status_code: status,
                retry_after_secs: None,
                error: Some(err_msg),
                error_code: Some("provider-unavailable".into()),
            };
        }

        // Some minimal gateways ignore `stream: true` and reply with a plain JSON 200 completion body.
        if !got_real_token && !content_type.contains("text/event-stream") {
            let trimmed = raw_body.trim();
            if trimmed.starts_with('{') {
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(err) = v.get("error") {
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err.as_str())
                            .unwrap_or("Upstream error")
                            .chars()
                            .take(240)
                            .collect();
                        return KeySlotProbeResult {
                            slot_id: slot_id.to_string(),
                            label: label.to_string(),
                            key_mask,
                            bolt: BoltState::Dead,
                            ttft_ms: None,
                            status_code: status,
                            retry_after_secs: None,
                            error: Some(msg),
                            error_code: Some("provider-unavailable".into()),
                        };
                    }
                    if v.get("choices").is_some()
                        || v.get("content").is_some()
                        || v.get("output").is_some()
                        || v.get("id").is_some()
                    {
                        got_real_token = true;
                    }
                }
            }
        }

        if !got_real_token {
            return KeySlotProbeResult {
                slot_id: slot_id.to_string(),
                label: label.to_string(),
                key_mask,
                bolt: BoltState::Dead,
                ttft_ms: None,
                status_code: status,
                retry_after_secs: None,
                error: Some("Stream closed without token delta".into()),
                error_code: Some("provider-unavailable".into()),
            };
        }

        let ttft_ms = started.elapsed().as_millis() as u64;
        KeySlotProbeResult {
            slot_id: slot_id.to_string(),
            label: label.to_string(),
            key_mask,
            bolt: BoltState::from_ttft_ms(ttft_ms),
            ttft_ms: Some(ttft_ms),
            status_code: status,
            retry_after_secs: None,
            error: None,
            error_code: None,
        }
    }

    pub async fn stream_chat<F>(
        &self,
        provider: &ProviderProfile,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        effort: Effort,
        on_delta: F,
    ) -> Result<LlmResponse, LlmError>
    where
        F: FnMut(LlmDelta) + Send,
    {
        if provider.base_url.trim().is_empty() {
            return Err(LlmError::Config("Provider base URL is empty".into()));
        }
        if model.trim().is_empty() {
            return Err(LlmError::Config("Model name is empty".into()));
        }
        match provider.format {
            ApiFormat::OpenAiChat => {
                self.stream_openai_chat(provider, model, messages, tools, effort, on_delta)
                    .await
            }
            ApiFormat::AnthropicMessages => {
                self.stream_anthropic(provider, model, messages, tools, effort, on_delta)
                    .await
            }
            ApiFormat::OpenAiResponses => {
                self.stream_openai_responses(provider, model, messages, tools, effort, on_delta)
                    .await
            }
        }
    }

    async fn stream_openai_chat<F>(
        &self,
        provider: &ProviderProfile,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        _effort: Effort,
        mut on_delta: F,
    ) -> Result<LlmResponse, LlmError>
    where
        F: FnMut(LlmDelta) + Send,
    {
        let base = provider.base_url.trim().trim_end_matches('/');
        let url = format!("{base}/chat/completions");

        let wire_messages: Vec<Value> = messages
            .iter()
            .map(|m| match m.role {
                ChatRole::System => json!({ "role": "system", "content": m.content }),
                ChatRole::User => json!({ "role": "user", "content": serialize_openai_user_content(m, model) }),
                ChatRole::Assistant => {
                    if m.tool_calls.is_empty() {
                        json!({ "role": "assistant", "content": m.content })
                    } else {
                        let calls: Vec<Value> = m
                            .tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": tc.arguments,
                                    }
                                })
                            })
                            .collect();
                        let mut msg_obj = json!({
                            "role": "assistant",
                            "content": if m.content.is_empty() { Value::Null } else { Value::String(m.content.clone()) },
                            "tool_calls": calls,
                        });
                        // DeepSeek Reasoner and similar thinking gateways reject assistant tool_calls
                        // messages that omit `reasoning_content` (HTTP 400) after a mid-chat model switch.
                        let model_lc = model.to_ascii_lowercase();
                        if model_lc.contains("deepseek")
                            || model_lc.contains("reasoner")
                            || model_lc.contains("thinking")
                        {
                            msg_obj["reasoning_content"] = Value::String(String::new());
                        }
                        msg_obj
                    }
                }
                ChatRole::Tool => json!({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id.as_deref().unwrap_or(""),
                    "content": m.content,
                }),
            })
            .collect();

        let mut payload = json!({
            "model": model,
            "messages": wire_messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            let wire_tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            payload["tools"] = Value::Array(wire_tools);
        }

        let mut req = self.http.post(&url).json(&payload);
        if !provider.api_key.trim().is_empty() {
            req = req.bearer_auth(provider.api_key.trim());
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_after = retry_delay(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::ApiStatus {
                status,
                body,
                retry_after,
            });
        }

        let mut out = LlmResponse::default();
        let mut partial_calls: Vec<ToolCall> = Vec::new();
        let retry_after = retry_delay(resp.headers());
        let mut sse = SseLineParser::default();
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            for data in sse.push(&bytes) {
                if data == "[DONE]" {
                    if out.finish_reason.is_empty() {
                        out.finish_reason = "done".into();
                    }
                    break;
                }
                let Ok(val) = serde_json::from_str::<Value>(&data) else {
                    if data.trim().is_empty() || data == "[DONE]" {
                        continue;
                    }
                    return Err(LlmError::Interrupted);
                };
                check_stream_event(&val, retry_after)?;
                if let Some(usage) = val.get("usage").and_then(Value::as_object) {
                    let input = usage
                        .get("prompt_tokens")
                        .or_else(|| usage.get("input_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let output = usage
                        .get("completion_tokens")
                        .or_else(|| usage.get("output_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if input > 0 || output > 0 {
                        out.usage = TokenUsage {
                            input_tokens: input,
                            output_tokens: output,
                        };
                        on_delta(LlmDelta::Usage(out.usage));
                    }
                }
                let Some(choice) = val
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|c| c.first())
                else {
                    continue;
                };
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    out.finish_reason = reason.to_string();
                }
                let Some(delta) = choice.get("delta") else {
                    continue;
                };
                if let Some(reasoning) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(Value::as_str)
                    && !reasoning.is_empty()
                {
                    out.reasoning.push_str(reasoning);
                    on_delta(LlmDelta::Reasoning(reasoning.to_string()));
                }
                if let Some(text) = delta.get("content").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.text.push_str(text);
                    on_delta(LlmDelta::Text(text.to_string()));
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        while partial_calls.len() <= idx {
                            partial_calls.push(ToolCall {
                                id: String::new(),
                                name: String::new(),
                                arguments: String::new(),
                            });
                        }
                        let slot = &mut partial_calls[idx];
                        let mut announced = false;
                        if let Some(id) = tc.get("id").and_then(Value::as_str)
                            && !id.is_empty()
                        {
                            slot.id = id.to_string();
                        }
                        if let Some(func) = tc.get("function") {
                            if let Some(name) = func.get("name").and_then(Value::as_str)
                                && !name.is_empty()
                            {
                                slot.name.push_str(name);
                                announced = true;
                            }
                            if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                                slot.arguments.push_str(args);
                            }
                        }
                        if announced {
                            on_delta(LlmDelta::ToolCallStart {
                                id: slot.id.clone(),
                                name: slot.name.clone(),
                            });
                        }
                    }
                }
            }
        }
        out.tool_calls = partial_calls
            .into_iter()
            .filter(|tc| !tc.name.is_empty())
            .collect();
        if out.finish_reason.is_empty() {
            return Err(LlmError::Interrupted);
        }
        if out.tool_calls.iter().any(|call| {
            !call.arguments.is_empty() && serde_json::from_str::<Value>(&call.arguments).is_err()
        }) {
            return Err(LlmError::Interrupted);
        }
        Ok(out)
    }

    async fn stream_anthropic<F>(
        &self,
        provider: &ProviderProfile,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        effort: Effort,
        mut on_delta: F,
    ) -> Result<LlmResponse, LlmError>
    where
        F: FnMut(LlmDelta) + Send,
    {
        let base = provider.base_url.trim().trim_end_matches('/');
        let url = if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        };

        let mut system_parts = Vec::new();
        let mut wire_messages: Vec<Value> = Vec::new();
        for m in messages {
            match m.role {
                ChatRole::System => system_parts.push(m.content.clone()),
                ChatRole::User => {
                    if let Some(last) = wire_messages.last_mut()
                        && last.get("role").and_then(Value::as_str) == Some("user")
                    {
                        if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                            if !m.content.is_empty() {
                                arr.push(json!({ "type": "text", "text": m.content }));
                            }
                        } else if let Some(prev) = last.get("content").and_then(Value::as_str) {
                            let merged = if prev.is_empty() {
                                m.content.clone()
                            } else if m.content.is_empty() {
                                prev.to_string()
                            } else {
                                format!("{prev}\n\n{}", m.content)
                            };
                            last["content"] = Value::String(merged);
                        }
                    } else {
                        wire_messages.push(json!({ "role": "user", "content": serialize_anthropic_user_content(m) }));
                    }
                }
                ChatRole::Assistant => {
                    let mut blocks = Vec::new();
                    if !m.content.is_empty() {
                        blocks.push(json!({ "type": "text", "text": m.content }));
                    }
                    for tc in &m.tool_calls {
                        let input: Value =
                            serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": input,
                        }));
                    }
                    if blocks.is_empty() {
                        blocks.push(json!({ "type": "text", "text": " " }));
                    }
                    wire_messages.push(json!({ "role": "assistant", "content": blocks }));
                }
                ChatRole::Tool => {
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id.as_deref().unwrap_or(""),
                        "content": m.content,
                    });
                    // Anthropic Messages API requires all tool_result blocks for a parallel
                    // assistant turn to be merged into a single consecutive `user` message.
                    if let Some(last) = wire_messages.last_mut()
                        && last.get("role").and_then(Value::as_str) == Some("user")
                        && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
                        && arr.first().and_then(|b| b.get("type")).and_then(Value::as_str)
                            == Some("tool_result")
                    {
                        arr.push(block);
                    } else {
                        wire_messages.push(json!({
                            "role": "user",
                            "content": [block],
                        }));
                    }
                }
            }
        }

        let max_tokens = match effort {
            Effort::Low => 2048,
            Effort::Medium => 4096,
            Effort::High => 8192,
            Effort::Max => 16384,
        };

        let mut payload = json!({
            "model": model,
            "max_tokens": max_tokens,
            "messages": wire_messages,
            "stream": true,
        });
        if !system_parts.is_empty() {
            payload["system"] = Value::String(system_parts.join("\n\n"));
        }
        if !tools.is_empty() {
            let wire_tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters,
                    })
                })
                .collect();
            payload["tools"] = Value::Array(wire_tools);
        }

        let mut req = self
            .http
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .json(&payload);
        if !provider.api_key.trim().is_empty() {
            req = req.header("x-api-key", provider.api_key.trim());
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_after = retry_delay(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::ApiStatus {
                status,
                body,
                retry_after,
            });
        }

        let mut out = LlmResponse::default();
        let mut active_tools: Vec<(usize, ToolCall)> = Vec::new();
        let retry_after = retry_delay(resp.headers());
        let mut sse = SseLineParser::default();
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            for data in sse.push(&bytes) {
                let Ok(val) = serde_json::from_str::<Value>(&data) else {
                    if data.trim().is_empty() || data == "[DONE]" {
                        continue;
                    }
                    return Err(LlmError::Interrupted);
                };
                check_stream_event(&val, retry_after)?;
                match val.get("type").and_then(Value::as_str).unwrap_or("") {
                    "message_stop" if out.finish_reason.is_empty() => {
                        out.finish_reason = "done".into()
                    }
                    "message_start" => {
                        if let Some(u) = val
                            .get("message")
                            .and_then(|m| m.get("usage"))
                            .and_then(Value::as_object)
                        {
                            out.usage.input_tokens = u
                                .get("input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(out.usage.input_tokens);
                        }
                    }
                    "content_block_start" => {
                        let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(cb) = val.get("content_block")
                            && cb.get("type").and_then(Value::as_str) == Some("tool_use")
                        {
                            let id = cb
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let name = cb
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            on_delta(LlmDelta::ToolCallStart {
                                id: id.clone(),
                                name: name.clone(),
                            });
                            active_tools.push((
                                idx,
                                ToolCall {
                                    id,
                                    name,
                                    arguments: String::new(),
                                },
                            ));
                        }
                    }
                    "content_block_delta" => {
                        let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(delta) = val.get("delta") {
                            match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                                "text_delta" => {
                                    if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                        out.text.push_str(t);
                                        on_delta(LlmDelta::Text(t.to_string()));
                                    }
                                }
                                "thinking_delta" => {
                                    if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                        out.reasoning.push_str(t);
                                        on_delta(LlmDelta::Reasoning(t.to_string()));
                                    }
                                }
                                "input_json_delta" => {
                                    if let Some(part) =
                                        delta.get("partial_json").and_then(Value::as_str)
                                        && let Some((_, tc)) =
                                            active_tools.iter_mut().find(|(i, _)| *i == idx)
                                    {
                                        tc.arguments.push_str(part);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(sr) = val
                            .get("delta")
                            .and_then(|d| d.get("stop_reason"))
                            .and_then(Value::as_str)
                        {
                            out.finish_reason = sr.to_string();
                        }
                        if let Some(u) = val.get("usage").and_then(Value::as_object) {
                            out.usage.output_tokens = u
                                .get("output_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(out.usage.output_tokens);
                            on_delta(LlmDelta::Usage(out.usage));
                        }
                    }
                    _ => {}
                }
            }
        }
        out.tool_calls = active_tools.into_iter().map(|(_, tc)| tc).collect();
        if out.finish_reason.is_empty() {
            return Err(LlmError::Interrupted);
        }
        if out.tool_calls.iter().any(|call| {
            !call.arguments.is_empty() && serde_json::from_str::<Value>(&call.arguments).is_err()
        }) {
            return Err(LlmError::Interrupted);
        }
        Ok(out)
    }

    async fn stream_openai_responses<F>(
        &self,
        provider: &ProviderProfile,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        effort: Effort,
        mut on_delta: F,
    ) -> Result<LlmResponse, LlmError>
    where
        F: FnMut(LlmDelta) + Send,
    {
        let base = provider.base_url.trim().trim_end_matches('/');
        let url = format!("{base}/responses");
        let mut input_items = Vec::new();
        for m in messages {
            match m.role {
                ChatRole::System => {
                    input_items.push(json!({ "role": "developer", "content": m.content }))
                }
                ChatRole::User => input_items.push(json!({ "role": "user", "content": m.content })),
                ChatRole::Assistant => {
                    if !m.content.is_empty() {
                        input_items.push(json!({ "role": "assistant", "content": m.content }));
                    }
                    for tc in &m.tool_calls {
                        input_items.push(json!({
                            "type": "function_call",
                            "call_id": tc.id,
                            "name": tc.name,
                            "arguments": tc.arguments,
                        }));
                    }
                }
                ChatRole::Tool => {
                    input_items.push(json!({
                        "type": "function_call_output",
                        "call_id": m.tool_call_id.as_deref().unwrap_or(""),
                        "output": m.content,
                    }));
                }
            }
        }
        let mut payload = json!({
            "model": model,
            "input": input_items,
            "stream": true,
        });

        let effort_label = match effort {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High | Effort::Max => "high",
        };
        payload["reasoning"] = json!({ "effort": effort_label });

        if !tools.is_empty() {
            let wire_tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    })
                })
                .collect();
            payload["tools"] = Value::Array(wire_tools);
        }
        let mut req = self.http.post(&url).json(&payload);
        if !provider.api_key.trim().is_empty() {
            req = req.bearer_auth(provider.api_key.trim());
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_after = retry_delay(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::ApiStatus {
                status,
                body,
                retry_after,
            });
        }
        let mut out = LlmResponse::default();
        let mut calls: Vec<(String, ToolCall)> = Vec::new();
        let retry_after = retry_delay(resp.headers());
        let mut sse = SseLineParser::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            for data in sse.push(&bytes) {
                let Ok(val) = serde_json::from_str::<Value>(&data) else {
                    if data.trim().is_empty() || data == "[DONE]" {
                        continue;
                    }
                    return Err(LlmError::Interrupted);
                };
                check_stream_event(&val, retry_after)?;
                match val.get("type").and_then(Value::as_str).unwrap_or("") {
                    "response.output_text.delta" => {
                        if let Some(d) = val.get("delta").and_then(Value::as_str) {
                            out.text.push_str(d);
                            on_delta(LlmDelta::Text(d.to_string()));
                        }
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        if let Some(d) = val.get("delta").and_then(Value::as_str) {
                            out.reasoning.push_str(d);
                            on_delta(LlmDelta::Reasoning(d.to_string()));
                        }
                    }
                    "response.output_item.added" => {
                        if let Some(item) = val.get("item")
                            && item.get("type").and_then(Value::as_str) == Some("function_call")
                        {
                            let item_id = item
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let call_id = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or(&item_id)
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            on_delta(LlmDelta::ToolCallStart {
                                id: call_id.clone(),
                                name: name.clone(),
                            });
                            calls.push((
                                item_id,
                                ToolCall {
                                    id: call_id,
                                    name,
                                    arguments: String::new(),
                                },
                            ));
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        let item_id = val.get("item_id").and_then(Value::as_str).unwrap_or("");
                        if let Some(d) = val.get("delta").and_then(Value::as_str)
                            && let Some((_, tc)) = calls.iter_mut().find(|(id, _)| id == item_id)
                        {
                            tc.arguments.push_str(d);
                        }
                    }
                    "response.completed" | "response.done" => {
                        out.finish_reason = "completed".into();
                        let usage_obj = val
                            .get("response")
                            .and_then(|r| r.get("usage"))
                            .or_else(|| val.get("usage"))
                            .and_then(Value::as_object);
                        if let Some(u) = usage_obj {
                            let input_tokens = u
                                .get("input_tokens")
                                .or_else(|| u.get("prompt_tokens"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let output_tokens = u
                                .get("output_tokens")
                                .or_else(|| u.get("completion_tokens"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            out.usage = TokenUsage {
                                input_tokens,
                                output_tokens,
                            };
                            on_delta(LlmDelta::Usage(out.usage));
                        }
                    }
                    _ => {}
                }
            }
        }
        out.tool_calls = calls.into_iter().map(|(_, tc)| tc).collect();
        if out.finish_reason.is_empty() {
            return Err(LlmError::Interrupted);
        }
        if out.tool_calls.iter().any(|call| {
            !call.arguments.is_empty() && serde_json::from_str::<Value>(&call.arguments).is_err()
        }) {
            return Err(LlmError::Interrupted);
        }
        Ok(out)
    }
}

#[derive(Default)]
struct SseLineParser {
    buf: String,
}

impl SseLineParser {
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        let mut out = Vec::new();
        while let Some(pos) = self.buf.find('\n') {
            let line = self.buf[..pos].trim_end_matches('\r').to_string();
            self.buf.drain(..=pos);
            if let Some(data) = line.strip_prefix("data:") {
                let trimmed = data.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, response::IntoResponse, routing::post};
    use tokio::net::TcpListener;

    async fn start_mock(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn streams_openai_chat_text_reasoning_tool_calls_and_usage() {
        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":34}}\n\n",
                    "data: [DONE]\n\n"
                )
            }),
        );
        let base = start_mock(app).await;
        let provider = ProviderProfile {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: base,
            format: ApiFormat::OpenAiChat,
            api_key: "sk-test".into(),
            models: vec!["gpt-test".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::Smart,
            key_pool: Vec::new(),
            rr_cursor: 0,
        };
        let client = LlmClient::new();
        let mut deltas = Vec::new();
        let res = client
            .stream_chat(
                &provider,
                "gpt-test",
                &[ChatMessage::user("hi")],
                &[],
                Effort::High,
                |d| deltas.push(d),
            )
            .await
            .unwrap();

        assert_eq!(res.text, "Hello world");
        assert_eq!(res.reasoning, "think ");
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].name, "read_file");
        assert_eq!(res.usage.input_tokens, 12);
        assert_eq!(res.usage.output_tokens, 34);
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, LlmDelta::Text(s) if s == "Hello "))
        );
    }

    #[tokio::test]
    async fn streams_anthropic_messages() {
        let app = Router::new().route(
            "/v1/messages",
            post(|| async {
                concat!(
                    "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50}}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done!\"}}\n\n",
                    "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"grep_search\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"foo\\\"}\"}}\n\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":25}}\n\n"
                )
            }),
        );
        let base = start_mock(app).await;
        let provider = ProviderProfile {
            id: "anth".into(),
            name: "Anthropic".into(),
            base_url: base,
            format: ApiFormat::AnthropicMessages,
            api_key: "sk-ant".into(),
            models: vec!["claude-test".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::Smart,
            key_pool: Vec::new(),
            rr_cursor: 0,
        };
        let client = LlmClient::new();
        let res = client
            .stream_chat(
                &provider,
                "claude-test",
                &[ChatMessage::system("sys"), ChatMessage::user("hi")],
                &[],
                Effort::Medium,
                |_| {},
            )
            .await
            .unwrap();

        assert_eq!(res.text, "Done!");
        assert_eq!(res.reasoning, "plan");
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].id, "tu_1");
        assert_eq!(res.tool_calls[0].arguments, "{\"query\":\"foo\"}");
        assert_eq!(res.usage.input_tokens, 50);
        assert_eq!(res.usage.output_tokens, 25);
    }

    #[tokio::test]
    async fn connectivity_probes_model_without_models_endpoint() {
        use axum::http::StatusCode;
        let app = Router::new()
            .route(
                "/models",
                axum::routing::get(|| async { (StatusCode::NOT_FOUND, "no models endpoint") }),
            )
            .route(
                "/chat/completions",
                post(|| async {
                    r#"{"id":"cmpl-1","choices":[{"message":{"role":"assistant","content":"pong"}}]}"#
                }),
            );
        let base = start_mock(app).await;
        let provider = ProviderProfile {
            id: "proxy".into(),
            name: "Proxy".into(),
            base_url: base,
            format: ApiFormat::OpenAiChat,
            api_key: "sk-test".into(),
            models: vec!["deepseek-v4".into()],
            enabled: false,
            pool_policy: zcode_core::PoolPolicy::Smart,
            key_pool: Vec::new(),
            rr_cursor: 0,
        };
        let check = LlmClient::new()
            .test_model_connectivity(&provider, "deepseek-v4")
            .await;
        assert!(check.ok);
        assert_eq!(check.status, 200);
        assert!(check.error_code.is_none());
    }

    #[tokio::test]
    async fn connectivity_classifies_auth_and_model_errors() {
        use axum::http::StatusCode;
        let app = Router::new()
            .route(
                "/auth/chat/completions",
                post(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        r#"{"error":{"message":"Invalid API key"}}"#,
                    )
                }),
            )
            .route(
                "/missing/chat/completions",
                post(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        r#"{"error":{"message":"The model `nope-1` does not exist"}}"#,
                    )
                }),
            );
        let base = start_mock(app).await;
        let client = LlmClient::new();

        let p_auth = ProviderProfile {
            id: "p1".into(),
            name: "P1".into(),
            base_url: format!("{base}/auth"),
            format: ApiFormat::OpenAiChat,
            api_key: "bad".into(),
            models: vec!["m1".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::Smart,
            key_pool: Vec::new(),
            rr_cursor: 0,
        };
        let c1 = client.test_model_connectivity(&p_auth, "m1").await;
        assert!(!c1.ok);
        assert_eq!(c1.status, 401);
        assert_eq!(c1.error_code.as_deref(), Some("auth-failed"));
        assert_eq!(c1.message, "Invalid API key");

        let p_missing = ProviderProfile {
            base_url: format!("{base}/missing"),
            ..p_auth
        };
        let c2 = client.test_model_connectivity(&p_missing, "nope-1").await;
        assert!(!c2.ok);
        assert_eq!(c2.status, 404);
        assert_eq!(c2.error_code.as_deref(), Some("model-not-found"));
    }

    #[tokio::test]
    async fn streaming_ttft_ignores_sse_comments_and_aborts_on_first_delta() {
        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    concat!(
                        ": OPENROUTER PROCESSING\n\n",
                        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                )
            }),
        );
        let base = start_mock(app).await;
        let provider = ProviderProfile {
            id: "sse".into(),
            name: "SSE".into(),
            base_url: base,
            format: ApiFormat::OpenAiChat,
            api_key: "sk-1234567890".into(),
            models: vec!["gpt-4o".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::Smart,
            key_pool: Vec::new(),
            rr_cursor: 0,
        };
        let check = LlmClient::new()
            .test_model_connectivity(&provider, "gpt-4o")
            .await;
        assert!(check.ok);
        assert_eq!(check.bolt, BoltState::Fast);
        assert!(check.ttft_ms.is_some());
        assert_eq!(check.active_keys_count, 1);
        assert_eq!(check.total_keys_count, 1);
    }

    #[tokio::test]
    async fn streaming_ttft_catches_in_stream_http_200_error() {
        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    concat!(
                        ": OPENROUTER PROCESSING\n\n",
                        "data: {\"error\":{\"message\":\"Upstream overloaded\"}}\n\n"
                    ),
                )
            }),
        );
        let base = start_mock(app).await;
        let provider = ProviderProfile {
            id: "err200".into(),
            name: "Err200".into(),
            base_url: base,
            format: ApiFormat::OpenAiChat,
            api_key: "sk-1234567890".into(),
            models: vec!["m1".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::Smart,
            key_pool: Vec::new(),
            rr_cursor: 0,
        };
        let check = LlmClient::new()
            .test_model_connectivity(&provider, "m1")
            .await;
        assert!(!check.ok);
        assert_eq!(check.bolt, BoltState::Dead);
        assert_eq!(check.message, "Upstream overloaded");
    }

    #[tokio::test]
    async fn parallel_key_pool_probe_tracks_fast_cooldown_and_dead_keys() {
        use axum::http::{HeaderMap, StatusCode};
        let app = Router::new().route(
            "/chat/completions",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth.contains("key-ok") {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
                    )
                        .into_response()
                } else if auth.contains("key-429") {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "30")],
                        r#"{"error":{"message":"Rate limit exceeded"}}"#,
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        r#"{"error":{"message":"Invalid key"}}"#,
                    )
                        .into_response()
                }
            }),
        );
        let base = start_mock(app).await;
        let mk_slot = |id: &str, key: &str| zcode_core::KeySlot {
            id: id.into(),
            label: id.into(),
            api_key: key.into(),
            enabled: true,
            paused_until: 0,
            last_status: 0,
            latency_ms: 0,
            requests: 0,
            failures: 0,
        };
        let provider = ProviderProfile {
            id: "pool".into(),
            name: "Pool".into(),
            base_url: base,
            format: ApiFormat::OpenAiChat,
            api_key: String::new(),
            models: vec!["m1".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::RoundRobin,
            key_pool: vec![
                mk_slot("k1", "sk-key-ok-1111"),
                mk_slot("k2", "sk-key-429-2222"),
                mk_slot("k3", "sk-key-bad-3333"),
            ],
            rr_cursor: 0,
        };
        let check = LlmClient::new()
            .test_model_connectivity(&provider, "m1")
            .await;
        assert!(check.ok);
        assert_eq!(check.bolt, BoltState::Fast);
        assert_eq!(check.active_keys_count, 1);
        assert_eq!(check.total_keys_count, 3);
        assert_eq!(check.key_results.len(), 3);
        assert_eq!(check.key_results[0].bolt, BoltState::Fast);
        assert_eq!(check.key_results[1].bolt, BoltState::Cooldown);
        assert_eq!(check.key_results[1].retry_after_secs, Some(30));
        assert_eq!(check.key_results[2].bolt, BoltState::Dead);
    }

    #[tokio::test]
    async fn site_key_pool_ping_probes_all_keys_in_parallel() {
        use axum::http::{HeaderMap, StatusCode};
        let app = Router::new().route(
            "/models",
            axum::routing::get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth.contains("sk-good-key-1111") {
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        r#"{"data":[{"id":"gpt-4o-mini"}]}"#,
                    )
                        .into_response()
                } else if auth.contains("sk-rate-key-2222") {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("content-type", "application/json"), ("retry-after", "25")],
                        r#"{"error":{"message":"rate limited"}}"#,
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        [("content-type", "application/json")],
                        r#"{"error":{"message":"invalid key"}}"#,
                    )
                        .into_response()
                }
            }),
        );
        let base = start_mock(app).await;
        let mk_slot = |id: &str, key: &str| zcode_core::KeySlot {
            id: id.into(),
            label: id.into(),
            api_key: key.into(),
            enabled: true,
            paused_until: 0,
            last_status: 0,
            latency_ms: 0,
            requests: 0,
            failures: 0,
        };
        let provider = ProviderProfile {
            id: "test-site-pool".into(),
            name: "Test Site Pool".into(),
            base_url: base,
            format: ApiFormat::OpenAiChat,
            api_key: String::new(),
            models: vec!["gpt-4o-mini".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::RoundRobin,
            key_pool: vec![
                mk_slot("k1", "sk-good-key-1111"),
                mk_slot("k2", "sk-rate-key-2222"),
                mk_slot("k3", "sk-dead-key-3333"),
            ],
            rr_cursor: 0,
        };

        let check = LlmClient::new().test_connection(&provider).await;
        assert!(check.ok, "expected ok=true, got {:?}", check);
        assert_eq!(check.total_keys_count, 3);
        assert_eq!(check.active_keys_count, 1);
        assert_eq!(check.key_results.len(), 3);
        assert_eq!(check.models, vec!["gpt-4o-mini".to_string()]);
        assert_eq!(check.key_results[0].status_code, 200);
        assert!(matches!(
            check.key_results[0].bolt,
            BoltState::Fast | BoltState::Normal
        ));
        assert_eq!(check.key_results[1].bolt, BoltState::Cooldown);
        assert_eq!(check.key_results[1].retry_after_secs, Some(25));
        assert_eq!(check.key_results[2].bolt, BoltState::Dead);
        assert_eq!(check.key_results[2].status_code, 401);
    }

    #[tokio::test]
    async fn all_stream_formats_reject_429_and_premature_eof() {
        use axum::{http::StatusCode, routing::post};
        for (format, path, fragment) in [
            (
                ApiFormat::OpenAiChat,
                "/chat/completions",
                json!({"choices":[{"delta":{"content":"partial"}}]}),
            ),
            (
                ApiFormat::AnthropicMessages,
                "/v1/messages",
                json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}),
            ),
            (
                ApiFormat::OpenAiResponses,
                "/responses",
                json!({"type":"response.output_text.delta","delta":"partial"}),
            ),
        ] {
            let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let base = start_mock(Router::new().route(
                path,
                post(move || {
                    let count = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let part = fragment.clone();
                    async move {
                        let data = format!("data: {part}\n\n");
                        let (status, body) = match count {
                            0 => (StatusCode::TOO_MANY_REQUESTS, String::new()),
                            1 => (
                                StatusCode::OK,
                                data + "data: {\"error\":{\"code\":\"rate_limit_exceeded\"}}\n\n",
                            ),
                            _ => (StatusCode::OK, data),
                        };
                        (status, [("retry-after", "81")], body)
                    }
                }),
            ))
            .await;
            let provider = ProviderProfile {
                id: "p".into(),
                name: "Test".into(),
                base_url: base,
                format,
                api_key: "test".into(),
                models: vec!["mock".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: vec![],
                rr_cursor: 0,
            };
            for i in 0..3 {
                let result = LlmClient::new()
                    .stream_chat(
                        &provider,
                        "mock",
                        &[ChatMessage::user("hi")],
                        &[],
                        Effort::Medium,
                        |_| {},
                    )
                    .await;
                if i < 2 {
                    assert!(
                        matches!(
                            result,
                            Err(LlmError::ApiStatus {
                                status: 429,
                                retry_after: Some(81),
                                ..
                            })
                        ),
                        "{path} {result:?}"
                    )
                } else {
                    assert!(
                        matches!(result, Err(LlmError::Interrupted)),
                        "{path} {result:?}"
                    )
                }
            }
        }
    }

    #[tokio::test]
    async fn anthropic_merges_parallel_tool_results_and_adjacent_user_messages() {
        use axum::{Json, routing::post};
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let cap_clone = std::sync::Arc::clone(&captured);
        let app = Router::new().route(
            "/v1/messages",
            post(move |Json(body): Json<Value>| {
                let cap = std::sync::Arc::clone(&cap_clone);
                async move {
                    if let Ok(mut guard) = cap.lock() {
                        guard.push(body);
                    }
                    "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
                     data: {\"type\":\"message_stop\"}\n\n"
                }
            }),
        );
        let base = start_mock(app).await;
        let provider = ProviderProfile {
            id: "ant-merge".into(),
            name: "Anthropic Merge".into(),
            base_url: base,
            format: ApiFormat::AnthropicMessages,
            api_key: "sk-ant-test".into(),
            models: vec!["claude-sonnet".into()],
            enabled: true,
            pool_policy: zcode_core::PoolPolicy::Smart,
            key_pool: vec![],
            rr_cursor: 0,
        };
        let messages = vec![
            ChatMessage::user("Original task"),
            ChatMessage::user("Prior tool results: read A"),
            ChatMessage::assistant(
                "",
                vec![
                    ToolCall {
                        id: "tc-1".into(),
                        name: "read_file".into(),
                        arguments: "{\"path\":\"a.txt\"}".into(),
                    },
                    ToolCall {
                        id: "tc-2".into(),
                        name: "read_file".into(),
                        arguments: "{\"path\":\"b.txt\"}".into(),
                    },
                ],
            ),
            ChatMessage::tool_result("tc-1", "read_file", "alpha"),
            ChatMessage::tool_result("tc-2", "read_file", "beta"),
            ChatMessage::user("Wrap up now"),
        ];
        let resp = LlmClient::new()
            .stream_chat(
                &provider,
                "claude-sonnet",
                &messages,
                &[],
                Effort::Medium,
                |_| {},
            )
            .await
            .expect("anthropic request succeeds");
        assert_eq!(resp.text, "ok");

        let guard = captured.lock().expect("captured lock");
        assert_eq!(guard.len(), 1);
        let wire = guard[0]["messages"].as_array().expect("wire messages array");
        assert_eq!(
            wire.len(),
            3,
            "expected alternating [user, assistant, user(tool_results+text)], got {wire:?}"
        );
        assert_eq!(wire[0]["role"], "user");
        let first_text = wire[0]["content"].as_str().unwrap_or("");
        assert!(first_text.contains("Original task"));
        assert!(first_text.contains("Prior tool results"));
        assert_eq!(wire[1]["role"], "assistant");
        assert_eq!(wire[2]["role"], "user");
        let last_blocks = wire[2]["content"].as_array().expect("merged user blocks");
        assert_eq!(last_blocks.len(), 3);
        assert_eq!(last_blocks[0]["type"], "tool_result");
        assert_eq!(last_blocks[0]["tool_use_id"], "tc-1");
        assert_eq!(last_blocks[1]["type"], "tool_result");
        assert_eq!(last_blocks[1]["tool_use_id"], "tc-2");
        assert_eq!(last_blocks[2]["type"], "text");
        assert_eq!(last_blocks[2]["text"], "Wrap up now");
    }

    #[test]
    fn multimodal_user_content_serializes_for_openai_anthropic_and_reasoner() {
        let msg = ChatMessage::user_with_parts(
            "What is on this screen?",
            vec![ContentPart::ImageBase64 {
                media_type: "image/png".to_string(),
                data: "iVBORw0KGgo=".to_string(),
            }],
        );

        let openai = serialize_openai_user_content(&msg, "gpt-4o");
        let arr = openai.as_array().expect("openai multimodal array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[1]["type"], "image_url");
        assert_eq!(
            arr[1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );

        let anthropic = serialize_anthropic_user_content(&msg);
        let a_arr = anthropic.as_array().expect("anthropic multimodal array");
        assert_eq!(a_arr.len(), 2);
        assert_eq!(a_arr[1]["type"], "image");
        assert_eq!(a_arr[1]["source"]["media_type"], "image/png");
        assert_eq!(a_arr[1]["source"]["data"], "iVBORw0KGgo=");

        let reasoner = serialize_openai_user_content(&msg, "deepseek-reasoner");
        assert!(reasoner.as_str().unwrap_or("").contains("не поддерживает vision"));

        let plain = ChatMessage::user("hello");
        assert_eq!(serialize_openai_user_content(&plain, "gpt-4o"), "hello");
    }
}
