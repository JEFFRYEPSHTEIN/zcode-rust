use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};
use tokio::task::JoinHandle;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum McpScope {
    #[default]
    User,
    Project,
    Global,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(flatten)]
    pub transport: McpTransport,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub scope: McpScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct McpConfig {
    #[serde(rename = "mcpServers", default)]
    pub servers: HashMap<String, McpServerConfig>,
}

#[derive(Deserialize)]
struct RawServerEntry {
    #[serde(rename = "type")]
    transport_type: Option<String>,
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    url: Option<String>,
    #[serde(default)]
    headers: HashMap<String, String>,
    timeout_ms: Option<u64>,
    enabled: Option<bool>,
    scope: Option<McpScope>,
}

impl RawServerEntry {
    fn into_config(self) -> Result<McpServerConfig, String> {
        let inferred_type = match self.transport_type.as_deref() {
            Some(t) => t.to_ascii_lowercase(),
            None if self.command.is_some() => "stdio".to_string(),
            None if self.url.is_some() => "http".to_string(),
            None => {
                return Err(
                    "Unable to determine MCP transport: specify 'type', 'command', or 'url'"
                        .to_string(),
                );
            }
        };

        let transport = match inferred_type.as_str() {
            "stdio" => {
                let command = self
                    .command
                    .ok_or_else(|| "Missing 'command' for stdio MCP server".to_string())?;
                McpTransport::Stdio {
                    command,
                    args: self.args,
                    env: self.env,
                }
            }
            "http" => {
                let url = self
                    .url
                    .ok_or_else(|| "Missing 'url' for http MCP server".to_string())?;
                McpTransport::Http {
                    url,
                    headers: self.headers,
                }
            }
            other => return Err(format!("Unsupported MCP transport type: '{other}'")),
        };

        Ok(McpServerConfig {
            transport,
            timeout_ms: self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            enabled: self.enabled.unwrap_or(true),
            scope: self.scope.unwrap_or_default(),
        })
    }
}

pub struct McpStore {
    path: PathBuf,
}

impl McpStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn workspace_store(workspace_root: &Path) -> Self {
        let dir = if workspace_root.ends_with(".zcode") {
            workspace_root.to_path_buf()
        } else {
            workspace_root.join(".zcode")
        };
        Self {
            path: dir.join("mcp.json"),
        }
    }

    pub fn default_user_store() -> Result<Self, String> {
        if let Some(zcode_home) = std::env::var_os("ZCODE_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self {
                path: PathBuf::from(zcode_home).join("mcp.json"),
            });
        }
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or_else(|| "Cannot resolve user home directory (HOME / USERPROFILE)".to_string())?;
        Ok(Self {
            path: home.join(".zcode").join("mcp.json"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn parse_flexible(raw_json: &str) -> Result<McpConfig, String> {
        let trimmed = raw_json.trim();
        if trimmed.is_empty() {
            return Ok(McpConfig::default());
        }

        let root: Value =
            serde_json::from_str(trimmed).map_err(|e| format!("Invalid MCP JSON: {e}"))?;
        let obj = root
            .as_object()
            .ok_or_else(|| "MCP config root must be a JSON object".to_string())?;

        let servers_obj = if let Some(inner) = obj.get("mcpServers") {
            inner
                .as_object()
                .ok_or_else(|| "'mcpServers' field must be a JSON object".to_string())?
        } else {
            obj
        };

        let mut servers = HashMap::with_capacity(servers_obj.len());
        for (name, val) in servers_obj {
            let entry: RawServerEntry = serde_json::from_value(val.clone())
                .map_err(|e| format!("Invalid config for MCP server '{name}': {e}"))?;
            servers.insert(name.clone(), entry.into_config()?);
        }

        Ok(McpConfig { servers })
    }

    pub async fn load(&self) -> Result<McpConfig, String> {
        match tokio::fs::read_to_string(&self.path).await {
            Ok(content) => Self::parse_flexible(&content),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(McpConfig::default()),
            Err(e) => Err(format!(
                "Failed to read MCP config '{}': {e}",
                self.path.display()
            )),
        }
    }

    pub async fn save(&self, config: &McpConfig) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| format!("Invalid MCP config path '{}'", self.path.display()))?;
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            format!(
                "Failed to create config directory '{}': {e}",
                parent.display()
            )
        })?;

        let serialized = serde_json::to_vec_pretty(config)
            .map_err(|e| format!("Failed to serialize MCP config: {e}"))?;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let tmp_path = parent.join(format!(".mcp.json.tmp.{pid}.{nonce}"));

        let mut file = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(|e| format!("Failed to create temp file '{}': {e}", tmp_path.display()))?;
        if let Err(e) = file.write_all(&serialized).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("Failed to write temp MCP file: {e}"));
        }
        if let Err(e) = file.sync_all().await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("Failed to fsync temp MCP file: {e}"));
        }
        drop(file);

        if let Err(e) = tokio::fs::rename(&tmp_path, &self.path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!(
                "Failed to atomically replace '{}': {e}",
                self.path.display()
            ));
        }

        Ok(())
    }
}

impl McpConfig {
    /// Merge global user config with workspace config (workspace entries override same-named keys).
    pub fn merge_with_workspace(mut user: McpConfig, workspace: McpConfig) -> McpConfig {
        for (name, mut cfg) in workspace.servers {
            cfg.scope = McpScope::Project;
            user.servers.insert(name, cfg);
        }
        user
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpReloadDiff {
    pub kept: Vec<String>,
    pub restarted: Vec<String>,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpServerStatus {
    pub name: String,
    pub status: String,
    pub enabled: bool,
    pub scope: McpScope,
    pub tools: Vec<McpToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn default_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpToolSpec {
    pub name: String,
    pub server_name: String,
    pub original_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_schema")]
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpContentBlock {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpCallResult {
    pub content: Vec<McpContentBlock>,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
    pub raw: Value,
}

#[derive(Debug, Deserialize)]
struct RawToolInfo {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "inputSchema", default = "default_schema")]
    input_schema: Value,
}

#[derive(Debug, Deserialize)]
struct ToolsListResponse {
    #[serde(default)]
    tools: Vec<RawToolInfo>,
    #[serde(rename = "nextCursor", default)]
    next_cursor: Option<String>,
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

struct StdioConnection {
    writer: Mutex<mpsc::Sender<String>>,
    pending: PendingMap,
    next_id: AtomicU64,
    child: Mutex<Child>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
    stderr_task: Option<JoinHandle<()>>,
}

impl StdioConnection {
    async fn spawn(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
    ) -> Result<Self, String> {
        let mut cmd = crate::background_command(command);
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let spawn_res = cmd.spawn();
        let mut child = match spawn_res {
            Ok(c) => c,
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::NotFound => {
                // On Windows, `.cmd`/`.bat` shims like `npx`, `uvx`, `pnpm` may fail
                // direct CreateProcess with NotFound; fall back to `cmd.exe /C` under CREATE_NO_WINDOW.
                let mut fallback = crate::background_command("cmd");
                fallback
                    .arg("/C")
                    .arg(command)
                    .args(args)
                    .envs(env)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                fallback.spawn().map_err(|e2| {
                    format!("Failed to spawn MCP stdio process '{command}' (direct: {e}; cmd /C: {e2})")
                })?
            }
            Err(e) => {
                return Err(format!("Failed to spawn MCP stdio process '{command}': {e}"));
            }
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to capture child stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to capture child stdout".to_string())?;
        let stderr = child.stderr.take();

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = Arc::clone(&pending);

        let (tx, mut rx) = mpsc::channel::<String>(128);

        let writer_task = tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(mut line) = rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
                    dispatch_jsonrpc_message(&pending_reader, msg).await;
                }
            }
            fail_all_pending(&pending_reader, "MCP stdio stream closed").await;
        });

        let stderr_task = stderr.map(|err_stream| {
            tokio::spawn(async move {
                let mut lines = BufReader::new(err_stream).lines();
                while let Ok(Some(_)) = lines.next_line().await {}
            })
        });

        Ok(Self {
            writer: Mutex::new(tx),
            pending,
            next_id: AtomicU64::new(1),
            child: Mutex::new(child),
            reader_task,
            writer_task,
            stderr_task,
        })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let serialized = serde_json::to_string(&payload)
            .map_err(|e| format!("Failed to serialize JSON-RPC request: {e}"))?;

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let send_res = {
            let sender = self.writer.lock().await;
            sender.send(serialized).await
        };

        if send_res.is_err() {
            self.pending.lock().await.remove(&id);
            return Err("MCP stdio stdin channel is closed".to_string());
        }

        rx.await
            .map_err(|_| "MCP stdio response channel cancelled".to_string())?
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let serialized = serde_json::to_string(&payload)
            .map_err(|e| format!("Failed to serialize JSON-RPC notification: {e}"))?;
        let sender = self.writer.lock().await;
        sender
            .send(serialized)
            .await
            .map_err(|_| "MCP stdio stdin channel is closed".to_string())
    }

    async fn shutdown(&self) {
        fail_all_pending(&self.pending, "MCP stdio client shutting down").await;
        {
            let mut child = self.child.lock().await;
            #[cfg(windows)]
            if let Some(pid) = child.id() {
                // Terminate full process tree on Windows so `cmd /C npx ...` does not leave orphaned node.exe.
                let mut tk = crate::background_command("taskkill");
                tk.args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let _ = tokio::time::timeout(Duration::from_millis(1500), tk.status()).await;
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
        self.reader_task.abort();
        self.writer_task.abort();
        if let Some(t) = &self.stderr_task {
            t.abort();
        }
    }
}

struct HttpConnection {
    client: reqwest::Client,
    url: String,
    headers: HeaderMap,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpConnection {
    fn new(url: String, raw_headers: &HashMap<String, String>) -> Result<Self, String> {
        let headers = build_header_map(raw_headers)?;
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {e}"))?;
        Ok(Self {
            client,
            url,
            headers,
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut req = self
            .client
            .post(&self.url)
            .headers(self.headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .json(&payload);

        if let Some(sid) = self.session_id.lock().await.clone() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("MCP HTTP POST failed for '{}': {e}", self.url))?;

        let status = resp.status();
        if let Some(sid_val) = resp.headers().get("mcp-session-id") {
            if let Ok(sid_str) = sid_val.to_str() {
                *self.session_id.lock().await = Some(sid_str.to_string());
            }
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let body_text = resp
            .text()
            .await
            .map_err(|e| format!("Failed reading MCP HTTP response body: {e}"))?;

        if !status.is_success() {
            return Err(format!(
                "MCP HTTP server returned status {status}: {body_text}"
            ));
        }

        let parsed: Value = if content_type.contains("text/event-stream") {
            extract_jsonrpc_from_sse_body(&body_text, id)?
        } else {
            serde_json::from_str(&body_text)
                .map_err(|e| format!("Invalid JSON-RPC response from HTTP MCP: {e}"))?
        };

        extract_jsonrpc_result(parsed)
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        let mut req = self
            .client
            .post(&self.url)
            .headers(self.headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .json(&payload);

        if let Some(sid) = self.session_id.lock().await.clone() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("MCP HTTP notification failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "MCP HTTP notification rejected with status {status}: {text}"
            ));
        }
        Ok(())
    }
}

enum LiveConnection {
    Stdio(StdioConnection),
    Http(HttpConnection),
}

impl LiveConnection {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let fut = async {
            match self {
                Self::Stdio(c) => c.request(method, params).await,
                Self::Http(c) => c.request(method, params).await,
            }
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| format!("MCP request '{method}' timed out after {timeout:?}"))?
    }

    async fn notify(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), String> {
        let fut = async {
            match self {
                Self::Stdio(c) => c.notify(method, params).await,
                Self::Http(c) => c.notify(method, params).await,
            }
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| format!("MCP notification '{method}' timed out after {timeout:?}"))?
    }

    async fn handshake(&self, timeout: Duration) -> Result<(), String> {
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "roots": { "listChanged": false }
            },
            "clientInfo": {
                "name": "zcode-agent",
                "version": "1.0.0"
            }
        });
        let _ = self.request("initialize", init_params, timeout).await?;
        self.notify("notifications/initialized", json!({}), timeout)
            .await?;
        Ok(())
    }

    async fn shutdown(&self) {
        if let Self::Stdio(c) = self {
            c.shutdown().await;
        }
    }
}

pub struct McpManager {
    config: RwLock<McpConfig>,
    connections: Mutex<HashMap<String, Arc<LiveConnection>>>,
}

impl McpManager {
    pub fn new(config: McpConfig) -> Self {
        Self {
            config: RwLock::new(config),
            connections: Mutex::new(HashMap::new()),
        }
    }

    pub async fn from_store(store: &McpStore) -> Result<Self, String> {
        let cfg = store.load().await?;
        Ok(Self::new(cfg))
    }

    /// Diff-based config reload: preserves live connections for unchanged enabled servers,
    /// shuts down only removed/disabled/modified servers.
    pub async fn reload_config_diff(&self, new_config: McpConfig) -> McpReloadDiff {
        let old_config = {
            let mut cfg_guard = self.config.write().await;
            std::mem::replace(&mut *cfg_guard, new_config.clone())
        };

        let mut diff = McpReloadDiff::default();
        let mut to_shutdown: Vec<String> = Vec::new();

        for (name, old_entry) in &old_config.servers {
            match new_config.servers.get(name) {
                None => {
                    diff.removed.push(name.clone());
                    to_shutdown.push(name.clone());
                }
                Some(new_entry) if !new_entry.enabled => {
                    diff.removed.push(name.clone());
                    to_shutdown.push(name.clone());
                }
                Some(new_entry) if new_entry != old_entry => {
                    diff.restarted.push(name.clone());
                    to_shutdown.push(name.clone());
                }
                Some(_) => {
                    diff.kept.push(name.clone());
                }
            }
        }
        for name in new_config.servers.keys() {
            if !old_config.servers.contains_key(name) {
                diff.added.push(name.clone());
            }
        }

        let dropped_conns: Vec<Arc<LiveConnection>> = {
            let mut guard = self.connections.lock().await;
            to_shutdown
                .iter()
                .filter_map(|name| guard.remove(name))
                .collect()
        };
        for conn in dropped_conns {
            conn.shutdown().await;
        }

        diff.kept.sort();
        diff.restarted.sort();
        diff.removed.sort();
        diff.added.sort();
        diff
    }

    pub async fn reload_config(&self, new_config: McpConfig) {
        let _ = self.reload_config_diff(new_config).await;
    }

    /// Snapshot of currently configured MCP servers and their live status/tools.
    /// Probes enabled servers with an 8s cap so a hung server never blocks the UI RPC.
    pub async fn probe_server_statuses(&self) -> Vec<McpServerStatus> {
        let entries: Vec<(String, McpServerConfig)> = {
            let cfg = self.config.read().await;
            let mut list: Vec<_> = cfg
                .servers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            list.sort_by(|a, b| a.0.cmp(&b.0));
            list
        };

        let mut results = Vec::with_capacity(entries.len());
        for (name, cfg) in entries {
            if !cfg.enabled {
                results.push(McpServerStatus {
                    name,
                    status: "disabled".to_string(),
                    enabled: false,
                    scope: cfg.scope,
                    tools: Vec::new(),
                    error: None,
                });
                continue;
            }
            let probe_timeout = Duration::from_millis(cfg.timeout_ms.clamp(1000, 8000));
            match tokio::time::timeout(probe_timeout, self.list_tools_for_server(&name)).await {
                Ok(Ok(tools)) => results.push(McpServerStatus {
                    name,
                    status: "connected".to_string(),
                    enabled: true,
                    scope: cfg.scope,
                    tools,
                    error: None,
                }),
                Ok(Err(err)) => results.push(McpServerStatus {
                    name,
                    status: "error".to_string(),
                    enabled: true,
                    scope: cfg.scope,
                    tools: Vec::new(),
                    error: Some(err),
                }),
                Err(_) => {
                    self.invalidate_connection(&name).await;
                    results.push(McpServerStatus {
                        name,
                        status: "error".to_string(),
                        enabled: true,
                        scope: cfg.scope,
                        tools: Vec::new(),
                        error: Some(format!(
                            "MCP initialization timed out after {}ms",
                            probe_timeout.as_millis()
                        )),
                    });
                }
            }
        }
        results
    }

    pub async fn list_tools_for_server(&self, server_name: &str) -> Result<Vec<McpToolSpec>, String> {
        let (conn, timeout) = self.get_or_connect(server_name).await?;
        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let res = match conn.request("tools/list", params, timeout).await {
                Ok(v) => v,
                Err(err) => {
                    self.invalidate_connection(server_name).await;
                    return Err(err);
                }
            };
            let parsed: ToolsListResponse = serde_json::from_value(res)
                .map_err(|e| format!("Invalid tools/list response from '{server_name}': {e}"))?;
            for t in parsed.tools {
                all_tools.push(McpToolSpec {
                    name: Self::format_prefixed_tool_name(server_name, &t.name),
                    server_name: server_name.to_string(),
                    original_name: t.name,
                    description: t.description,
                    input_schema: t.input_schema,
                });
            }
            match parsed.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(all_tools)
    }

    pub fn format_prefixed_tool_name(server: &str, tool: &str) -> String {
        format!("mcp__{server}__{tool}")
    }

    pub fn parse_prefixed_tool_name(prefixed: &str) -> Result<(&str, &str), String> {
        let rest = prefixed
            .strip_prefix("mcp__")
            .ok_or_else(|| format!("Tool '{prefixed}' is missing 'mcp__' prefix"))?;
        let (server, tool) = rest.split_once("__").ok_or_else(|| {
            format!("Tool '{prefixed}' must follow format 'mcp__<server>__<tool>'")
        })?;
        if server.is_empty() || tool.is_empty() {
            return Err(format!(
                "Invalid empty server or tool segment in '{prefixed}'"
            ));
        }
        Ok((server, tool))
    }

    async fn get_or_connect(
        &self,
        server_name: &str,
    ) -> Result<(Arc<LiveConnection>, Duration), String> {
        let server_cfg = {
            let cfg = self.config.read().await;
            let entry = cfg
                .servers
                .get(server_name)
                .ok_or_else(|| format!("Unknown MCP server '{server_name}'"))?;
            if !entry.enabled {
                return Err(format!("MCP server '{server_name}' is disabled"));
            }
            entry.clone()
        };

        let timeout = Duration::from_millis(server_cfg.timeout_ms.max(100));

        let mut guard = self.connections.lock().await;
        if let Some(existing) = guard.get(server_name) {
            return Ok((Arc::clone(existing), timeout));
        }

        let live = match &server_cfg.transport {
            McpTransport::Stdio { command, args, env } => {
                LiveConnection::Stdio(StdioConnection::spawn(command, args, env).await?)
            }
            McpTransport::Http { url, headers } => {
                LiveConnection::Http(HttpConnection::new(url.clone(), headers)?)
            }
        };

        if let Err(e) = live.handshake(timeout).await {
            live.shutdown().await;
            return Err(format!(
                "MCP handshake failed for server '{server_name}': {e}"
            ));
        }

        let arc_conn = Arc::new(live);
        guard.insert(server_name.to_string(), Arc::clone(&arc_conn));
        Ok((arc_conn, timeout))
    }

    async fn invalidate_connection(&self, server_name: &str) {
        let removed = self.connections.lock().await.remove(server_name);
        if let Some(conn) = removed {
            conn.shutdown().await;
        }
    }

    pub async fn list_tools(&self) -> Vec<McpToolSpec> {
        let enabled_servers: Vec<String> = {
            let cfg = self.config.read().await;
            let mut names: Vec<String> = cfg
                .servers
                .iter()
                .filter(|(_, s)| s.enabled)
                .map(|(k, _)| k.clone())
                .collect();
            names.sort();
            names
        };

        let mut all_tools = Vec::new();

        for server_name in enabled_servers {
            let (conn, timeout) = match self.get_or_connect(&server_name).await {
                Ok(pair) => pair,
                Err(_) => continue,
            };

            let mut cursor: Option<String> = None;
            loop {
                let params = match &cursor {
                    Some(c) => json!({ "cursor": c }),
                    None => json!({}),
                };

                let res = match conn.request("tools/list", params, timeout).await {
                    Ok(v) => v,
                    Err(_) => {
                        self.invalidate_connection(&server_name).await;
                        break;
                    }
                };

                let parsed: ToolsListResponse = match serde_json::from_value(res) {
                    Ok(p) => p,
                    Err(_) => break,
                };

                for t in parsed.tools {
                    all_tools.push(McpToolSpec {
                        name: Self::format_prefixed_tool_name(&server_name, &t.name),
                        server_name: server_name.clone(),
                        original_name: t.name,
                        description: t.description,
                        input_schema: t.input_schema,
                    });
                }

                match parsed.next_cursor {
                    Some(next) if !next.is_empty() => cursor = Some(next),
                    _ => break,
                }
            }
        }

        all_tools
    }

    pub async fn call_tool(
        &self,
        prefixed_name: &str,
        arguments: Value,
    ) -> Result<McpCallResult, String> {
        let (server_name, tool_name) = Self::parse_prefixed_tool_name(prefixed_name)?;
        let (conn, timeout) = self.get_or_connect(server_name).await?;

        let params = json!({
            "name": tool_name,
            "arguments": arguments,
        });

        let raw = match conn.request("tools/call", params, timeout).await {
            Ok(v) => v,
            Err(err) => {
                if err.contains("closed") || err.contains("timed out") {
                    self.invalidate_connection(server_name).await;
                }
                return Err(err);
            }
        };

        let is_error = raw
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let content: Vec<McpContentBlock> = raw
            .get("content")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        Ok(McpCallResult {
            content,
            is_error,
            raw,
        })
    }

    pub async fn shutdown_all(&self) {
        let drained: Vec<Arc<LiveConnection>> = {
            let mut guard = self.connections.lock().await;
            guard.drain().map(|(_, conn)| conn).collect()
        };
        for conn in drained {
            conn.shutdown().await;
        }
    }
}

fn build_header_map(raw: &HashMap<String, String>) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (k, v) in raw {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| format!("Invalid HTTP header name '{k}': {e}"))?;
        let val = HeaderValue::from_str(v)
            .map_err(|e| format!("Invalid HTTP header value for '{k}': {e}"))?;
        map.insert(name, val);
    }
    Ok(map)
}

fn extract_jsonrpc_from_sse_body(sse_text: &str, expected_id: u64) -> Result<Value, String> {
    let mut last_json: Option<Value> = None;
    for line in sse_text.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(val) = serde_json::from_str::<Value>(data.trim()) {
                if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
                    return Ok(val);
                }
                last_json = Some(val);
            }
        }
    }
    last_json.ok_or_else(|| "No JSON-RPC payload found in SSE HTTP response".to_string())
}

fn extract_jsonrpc_result(msg: Value) -> Result<Value, String> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown JSON-RPC error");
        return Err(format!("MCP JSON-RPC error ({code}): {message}"));
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

async fn dispatch_jsonrpc_message(pending: &PendingMap, msg: Value) {
    let Some(id) = msg.get("id").and_then(Value::as_u64) else {
        return;
    };
    let sender = pending.lock().await.remove(&id);
    if let Some(tx) = sender {
        let _ = tx.send(extract_jsonrpc_result(msg));
    }
}

async fn fail_all_pending(pending: &PendingMap, reason: &str) {
    let mut guard = pending.lock().await;
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(reason.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("zcode_mcp_test_{label}_{nanos}"))
    }

    #[tokio::test]
    async fn store_parses_wrapped_and_flat_and_saves_atomically() {
        let dir = unique_temp_dir("store");
        let store = McpStore::new(dir.join("mcp.json"));

        let flat_json = r#"{
            "fs": {
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem"],
                "timeout_ms": 15000
            },
            "remote": {
                "type": "http",
                "url": "http://127.0.0.1:9999/mcp",
                "enabled": false,
                "scope": "project"
            }
        }"#;

        let parsed = McpStore::parse_flexible(flat_json);
        assert!(parsed.is_ok());
        let cfg = parsed.unwrap_or_default();
        assert_eq!(cfg.servers.len(), 2);
        assert!(cfg.servers["fs"].enabled);
        assert_eq!(cfg.servers["fs"].timeout_ms, 15_000);
        assert!(!cfg.servers["remote"].enabled);
        assert_eq!(cfg.servers["remote"].scope, McpScope::Project);

        let save_res = store.save(&cfg).await;
        assert!(save_res.is_ok());

        let loaded = store.load().await;
        assert_eq!(loaded.ok(), Some(cfg));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn http_mcp_handshake_list_and_call_tool() {
        let listener = TcpListener::bind("127.0.0.1:0").await;
        assert!(listener.is_ok());
        let Ok(listener) = listener else { return };
        let Ok(addr) = listener.local_addr() else { return };

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body = req_str.split("\r\n\r\n").nth(1).unwrap_or("");
                    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                    let id = parsed.get("id").cloned().unwrap_or(Value::Null);
                    let method = parsed
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("");

                    let resp_json = match method {
                        "initialize" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2024-11-05",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "mock-http", "version": "0.1.0" }
                            }
                        }),
                        "notifications/initialized" => json!({"ok": true}),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "echo",
                                    "description": "Echoes message",
                                    "inputSchema": { "type": "object" }
                                }]
                            }
                        }),
                        "tools/call" => {
                            let msg = parsed
                                .pointer("/params/arguments/msg")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{ "type": "text", "text": format!("echo:{msg}") }],
                                    "isError": false
                                }
                            })
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "Method not found" }
                        }),
                    };

                    let body_bytes = serde_json::to_vec(&resp_json).unwrap_or_default();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_bytes.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body_bytes).await;
                });
            }
        });

        let mut servers = HashMap::new();
        servers.insert(
            "demo".to_string(),
            McpServerConfig {
                transport: McpTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: HashMap::new(),
                },
                timeout_ms: 3_000,
                enabled: true,
                scope: McpScope::User,
            },
        );

        let manager = McpManager::new(McpConfig { servers });
        let tools = manager.list_tools().await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp__demo__echo");

        let res = manager
            .call_tool("mcp__demo__echo", json!({ "msg": "hello" }))
            .await;
        assert!(res.is_ok());
        if let Ok(call_out) = res {
            assert!(!call_out.is_error);
            assert_eq!(
                call_out.content.first().and_then(|c| c.text.as_deref()),
                Some("echo:hello")
            );
        }

        manager.shutdown_all().await;
        server_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_mcp_lifecycle_timeout_and_shutdown() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"sh","version":"1"}}}\n'
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ping","description":"pong"}]}}\n'
      ;;
    *'"method":"tools/call"'*)
      if printf '%s' "$line" | grep -q '"slow":true'; then
        sleep 5
      fi
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"pong"}],"isError":false}}\n'
      ;;
  esac
done
"#;

        let mut servers = HashMap::new();
        servers.insert(
            "localsh".to_string(),
            McpServerConfig {
                transport: McpTransport::Stdio {
                    command: "sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: HashMap::new(),
                },
                timeout_ms: 400,
                enabled: true,
                scope: McpScope::User,
            },
        );

        let manager = McpManager::new(McpConfig { servers });
        let tools = manager.list_tools().await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp__localsh__ping");

        let fast = manager.call_tool("mcp__localsh__ping", json!({})).await;
        assert!(fast.is_ok());

        let slow = manager
            .call_tool("mcp__localsh__ping", json!({ "slow": true }))
            .await;
        assert!(slow.is_err());

        manager.shutdown_all().await;
    }

    #[tokio::test]
    async fn diff_reload_and_workspace_merge_behave_accurately() {
        let mut user = McpConfig::default();
        user.servers.insert(
            "keep".into(),
            McpServerConfig {
                transport: McpTransport::Http {
                    url: "http://127.0.0.1:9991/mcp".into(),
                    headers: HashMap::new(),
                },
                timeout_ms: 5000,
                enabled: true,
                scope: McpScope::User,
            },
        );
        user.servers.insert(
            "modify".into(),
            McpServerConfig {
                transport: McpTransport::Http {
                    url: "http://127.0.0.1:9992/mcp".into(),
                    headers: HashMap::new(),
                },
                timeout_ms: 5000,
                enabled: true,
                scope: McpScope::User,
            },
        );
        user.servers.insert(
            "drop".into(),
            McpServerConfig {
                transport: McpTransport::Http {
                    url: "http://127.0.0.1:9993/mcp".into(),
                    headers: HashMap::new(),
                },
                timeout_ms: 5000,
                enabled: true,
                scope: McpScope::User,
            },
        );

        let manager = McpManager::new(user.clone());

        let mut next = McpConfig::default();
        next.servers
            .insert("keep".into(), user.servers["keep"].clone());
        let mut mod_cfg = user.servers["modify"].clone();
        mod_cfg.timeout_ms = 9000;
        next.servers.insert("modify".into(), mod_cfg);
        next.servers.insert(
            "added".into(),
            McpServerConfig {
                transport: McpTransport::Http {
                    url: "http://127.0.0.1:9994/mcp".into(),
                    headers: HashMap::new(),
                },
                timeout_ms: 5000,
                enabled: false,
                scope: McpScope::User,
            },
        );

        let diff = manager.reload_config_diff(next).await;
        assert_eq!(diff.kept, vec!["keep"]);
        assert_eq!(diff.restarted, vec!["modify"]);
        assert_eq!(diff.removed, vec!["drop"]);
        assert_eq!(diff.added, vec!["added"]);

        let mut ws = McpConfig::default();
        ws.servers.insert(
            "keep".into(),
            McpServerConfig {
                transport: McpTransport::Http {
                    url: "http://127.0.0.1:7777/ws-override".into(),
                    headers: HashMap::new(),
                },
                timeout_ms: 3000,
                enabled: true,
                scope: McpScope::Project,
            },
        );
        let merged = McpConfig::merge_with_workspace(user, ws);
        assert_eq!(merged.servers["keep"].scope, McpScope::Project);
        assert_eq!(merged.servers["keep"].timeout_ms, 3000);
    }
}
