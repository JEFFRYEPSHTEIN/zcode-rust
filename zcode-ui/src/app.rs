use crate::{
    files,
    state::{Change, Failure, Store},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as AxumPath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::{
    convert::Infallible,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_stream::{StreamExt, wrappers::BroadcastStream};
use zcode_browser::BrowserController;
use zcode_core::{
    ApiFormat, DeviceRecord, DeviceStatus, DeviceStore, DeviceTransport, PoolPolicy, ProjectStore,
    ProviderProfile, ProviderStore,
};
use zcode_runtime::AgentRuntime;

#[derive(Clone)]
pub(crate) struct App {
    root: Arc<PathBuf>,
    pub(crate) state_dir: Arc<PathBuf>,
    store: Arc<Mutex<Store>>,
    providers: Arc<Mutex<ProviderStore>>,
    projects: Arc<Mutex<ProjectStore>>,
    devices: Arc<Mutex<DeviceStore>>,
    pub(crate) runtime: AgentRuntime,
    #[allow(dead_code)]
    worker_enabled: bool,
}

#[derive(Debug)]
struct WebFailure(Failure);

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(dead_code)]
pub(crate) struct Page {
    pub id: u64,
    pub project: String,
    pub file: String,
    pub view: String,
    pub tab: String,
    pub q: String,
    pub template: String,
    pub attach: String,
    pub line: usize,
}

pub fn router(root: &Path) -> io::Result<Router> {
    build_router(root, false, false)
}

pub fn router_with_runtime(root: &Path) -> io::Result<Router> {
    build_router(root, true, false)
}

pub fn router_desktop(root: &Path) -> io::Result<Router> {
    build_router(root, true, true)
}

fn build_router(root: &Path, start_worker: bool, portable_root: bool) -> io::Result<Router> {
    let root = root.canonicalize()?;
    let state_dir = if root.join("zcode-ui").is_dir() {
        root.join("zcode-ui/.state")
    } else if portable_root {
        root.join(".state")
    } else {
        return Err(io::Error::other("ZCODE_UI_ROOT must contain zcode-ui/"));
    };

    let store = Arc::new(Mutex::new(Store::open(&state_dir)?));
    let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir)?));
    let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir)?));
    let devices = Arc::new(Mutex::new(DeviceStore::open(&state_dir)?));
    let browser = BrowserController::new(vec![root.clone(), state_dir.clone()]).with_profile_dir(state_dir.join("planet-profile"));
    let runtime = AgentRuntime::new(
        root.clone(),
        state_dir.clone(),
        store.clone(),
        providers.clone(),
        projects.clone(),
        browser,
    );
    if start_worker {
        runtime.start_worker();
    }

    let state = App {
        root: Arc::new(root.clone()),
        state_dir: Arc::new(state_dir.clone()),
        store,
        providers,
        projects,
        devices,
        runtime,
        worker_enabled: start_worker,
    };

    let api = Router::new()
        // Real runtime & native desktop JSON/SSE API
        .route("/api/events", get(events_sse))
        .route("/api/providers", get(api_list_providers).post(api_upsert_provider))
        .route("/api/providers/delete", post(api_delete_provider))
        .route("/api/providers/defaults", post(api_set_provider_defaults))
        .route("/api/providers/test", post(api_test_provider))
        .route("/api/providers/pool/slot", post(api_pool_add_slot))
        .route("/api/providers/pool/slot/delete", post(api_pool_delete_slot))
        .route("/api/providers/pool/slot/toggle", post(api_pool_toggle_slot))
        .route("/api/providers/pool/policy", post(api_pool_set_policy))
        .route("/api/providers/pool/reset-pauses", post(api_pool_reset_pauses))
        .route("/api/providers/pool/check", post(api_pool_check))
        .route("/api/providers/priorities", post(api_set_model_priorities))
        .route("/api/projects", get(api_list_projects).post(api_upsert_project))
        .route("/api/projects/delete", post(api_delete_project))
        .route("/api/devices", get(api_list_devices).post(api_upsert_device))
        .route("/api/devices/connect", post(api_connect_device))
        .route("/api/devices/install-cli", post(api_install_device_cli))
        .route("/api/devices/disconnect", post(api_disconnect_device))
        .route("/api/devices/delete", post(api_delete_device))
        .route("/api/devices/settings", post(api_device_settings))
        .merge(crate::api_browser::routes())
        .route("/api/terminal/info", get(api_terminal_info))
        .route("/api/terminal/exec", post(api_terminal_exec))
        .route("/api/workspace/files", get(api_workspace_files))
        .route("/api/workspace/file", get(api_workspace_file))
        .route("/api/workspace/review", get(api_workspace_review))
        .route("/api/tasks/fork", post(api_fork_task))
        .route("/api/composer/suggest", get(api_composer_suggest))
        // Core subsystem APIs (ApprovalGate, Checkpoints, Usage, Archives, MCP, Capabilities, Subagents)
        .route("/api/approvals", get(api_list_approvals))
        .route("/api/runs/{id}/approve", post(api_approve_run))
        .route("/api/checkpoints/{id}/rollback", post(api_rollback_checkpoint))
        .route("/api/usage", get(api_usage_report))
        .route("/api/archives", get(api_list_archives).delete(api_clear_archives))
        .route("/api/archives/auto", post(api_auto_archive))
        .route("/api/mcp", get(api_list_mcp).post(api_save_mcp))
        .route("/api/mcp/reload", post(api_reload_mcp))
        .route("/api/capabilities/skills", get(api_list_skills).post(api_save_skill))
        .route("/api/capabilities/skills/delete", post(api_delete_skill))
        .route("/api/capabilities/commands", get(api_list_commands).post(api_save_commands))
        .route("/api/capabilities/hooks", get(api_list_hooks).post(api_save_hooks))
        .route("/api/capabilities/memory", get(api_list_memory).post(api_save_memory))
        .route("/api/capabilities/memory/delete", post(api_delete_memory))
        .route("/api/subagents", get(api_list_subagents))
        .with_state(state.clone());

    // Original @zcode/web build: static assets + SPA fallback, bootstrap
    // server-info and the channel RPC WebSocket.
    let workspace = if root.join("zcode-ui").is_dir() {
        root.join("zcode-ui")
    } else {
        root.clone()
    };
    let providers = std::sync::Arc::new(
        crate::provider_store::ProviderStore::open(&workspace, &state_dir)
            .map_err(|e| io::Error::other(format!("provider catalog: {e}")))?,
    );
    let settings = std::sync::Arc::new(
        crate::setting_store::SettingStore::open(&state_dir)
            .map_err(|e| io::Error::other(format!("settings store: {e}")))?,
    );
    let virtual_projects = std::sync::Arc::new(
        crate::project_store::ProjectStore::open(&state_dir, workspace.clone())
            .map_err(|e| io::Error::other(format!("project store: {e}")))?,
    );
    let web = crate::web::web_router_with_stores(
        workspace.join(".zcode-src/packages/web/dist"),
        workspace,
        env!("CARGO_PKG_VERSION"),
        providers,
        settings,
        virtual_projects,
        state.store.clone(),
        Some(state.providers.clone()),
        Some(state.runtime.clone()),
    );

    Ok(web
        .merge(api)
        .layer(DefaultBodyLimit::max(512 * 1024))
        .layer(middleware::from_fn(local_only)))
}

fn header_value<'a>(map: &'a HeaderMap, key: &str) -> Option<&'a str> {
    map.get(key)?.to_str().ok()
}
async fn local_only(req: Request, next: Next) -> Response {
    let headers = req.headers();
    let Some(host) = header_value(headers, "host").and_then(|v| v.parse::<Authority>().ok()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !matches!(host.host(), "127.0.0.1" | "localhost" | "[::1]") || host.as_str().contains('@') {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.method() == axum::http::Method::POST
        && header_value(headers, "origin") != Some(&format!("http://{host}"))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        // The original @zcode/web build ships one inline theme-bootstrap
        // script, workers/preview panes via blob:, and same-origin /api + /ws.
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; connect-src 'self' ws: wss: https://zcode.z.ai https://*.z.ai http://127.0.0.1:41740; img-src 'self' data: blob: http://127.0.0.1:41740 https://www.google.com; font-src 'self' data:; worker-src 'self' blob:; child-src 'self' blob:; frame-src 'self' blob: https: http:; manifest-src 'self'; media-src 'self' blob: data:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

impl IntoResponse for WebFailure {
    fn into_response(self) -> Response {
        let (status, reason) = match self.0 {
            Failure::Invalid => (
                StatusCode::BAD_REQUEST,
                "Проверьте текст, файл и выбранный проект.",
            ),
            Failure::Missing => (
                StatusCode::NOT_FOUND,
                "Не удалось найти задачу или файл в проекте.",
            ),
            Failure::Archived => (
                StatusCode::CONFLICT,
                "Восстановите задачу из архива перед добавлением сообщения.",
            ),
            Failure::Storage => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Не удалось прочитать или сохранить задачи на сервере.",
            ),
        };
        (status, Html(format!("<!doctype html><meta charset=utf-8><title>ZCode Error</title><p>{reason}</p>"))).into_response()
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, WebFailure> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| WebFailure(Failure::Storage))?
        .map_err(WebFailure)
}

async fn events_sse(
    State(app): State<App>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = app.runtime.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(ev) => serde_json::to_string(&ev)
            .ok()
            .map(|data| Ok(SseEvent::default().data(data))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[derive(Serialize)]
struct ProvidersPayload {
    default_provider: String,
    default_model: String,
    providers: Vec<zcode_core::PublicProviderProfile>,
}

async fn api_list_providers(State(app): State<App>) -> Response {
    let Ok(guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let reg = guard.registry();
    Json(ProvidersPayload {
        default_provider: reg.default_provider.clone(),
        default_model: reg.default_model.clone(),
        providers: guard.public_list(),
    })
    .into_response()
}

#[derive(Deserialize)]
struct UpsertProviderInput {
    id: String,
    name: String,
    base_url: String,
    #[serde(default)]
    format: ApiFormat,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
}

fn default_enabled() -> bool {
    true
}

async fn api_upsert_provider(
    State(app): State<App>,
    Json(input): Json<UpsertProviderInput>,
) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let profile = ProviderProfile {
        id: input.id,
        name: input.name,
        base_url: input.base_url,
        format: input.format,
        api_key: input.api_key,
        models: input.models,
        enabled: input.enabled,
        pool_policy: PoolPolicy::Smart,
        key_pool: Vec::new(),
        rr_cursor: 0,
    };
    match guard.upsert(profile) {
        Ok(()) => Json(serde_json::json!({ "ok": true, "providers": guard.public_list() }))
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct IdInput {
    id: String,
}

async fn api_delete_provider(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.remove(&input.id) {
        Ok(removed) => Json(serde_json::json!({ "ok": true, "removed": removed })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DefaultsInput {
    provider: String,
    model: String,
}

async fn api_set_provider_defaults(
    State(app): State<App>,
    Json(input): Json<DefaultsInput>,
) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.set_defaults(input.provider, input.model) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_test_provider(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let profile = {
        let Ok(guard) = app.providers.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        guard.find(&input.id).cloned()
    };
    let Some(profile) = profile else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "message": "Provider not found" })),
        )
            .into_response();
    };
    let check = app.runtime.llm().test_connection(&profile).await;
    Json(check).into_response()
}

#[derive(Deserialize)]
struct PoolSlotAddInput {
    provider_id: String,
    #[serde(default)]
    label: String,
    api_key: String,
}

async fn api_pool_add_slot(
    State(app): State<App>,
    Json(input): Json<PoolSlotAddInput>,
) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.add_slot(&input.provider_id, input.label, input.api_key) {
        Ok(slot) => Json(serde_json::json!({ "ok": true, "slot": slot })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PoolSlotIdInput {
    provider_id: String,
    slot_id: String,
}

async fn api_pool_delete_slot(
    State(app): State<App>,
    Json(input): Json<PoolSlotIdInput>,
) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.remove_slot(&input.provider_id, &input.slot_id) {
        Ok(removed) => Json(serde_json::json!({ "ok": true, "removed": removed })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PoolSlotToggleInput {
    provider_id: String,
    slot_id: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    pause_secs: Option<u64>,
}

async fn api_pool_toggle_slot(
    State(app): State<App>,
    Json(input): Json<PoolSlotToggleInput>,
) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.toggle_slot(
        &input.provider_id,
        &input.slot_id,
        input.enabled,
        input.pause_secs,
    ) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PoolPolicyInput {
    provider_id: String,
    policy: PoolPolicy,
}

async fn api_pool_set_policy(
    State(app): State<App>,
    Json(input): Json<PoolPolicyInput>,
) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.set_pool_policy(&input.provider_id, input.policy) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_pool_reset_pauses(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.reset_pauses(&input.id) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_pool_check(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let profile = {
        let Ok(guard) = app.providers.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        guard.find(&input.id).cloned()
    };
    let Some(profile) = profile else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "Provider not found" })),
        )
            .into_response();
    };
    let mut results = Vec::new();
    if profile.key_pool.is_empty() && !profile.api_key.trim().is_empty() {
        let check = app.runtime.llm().test_connection(&profile).await;
        results.push(serde_json::json!({
            "slot_id": "primary",
            "label": "Основной ключ",
            "ok": check.ok,
            "status": check.status,
            "latency_ms": check.latency_ms,
            "message": check.message,
        }));
    }
    for slot in &profile.key_pool {
        let mut probe = profile.clone();
        probe.api_key = slot.api_key.clone();
        let check = app.runtime.llm().test_connection(&probe).await;
        if let Ok(mut guard) = app.providers.lock() {
            guard.record_slot_result(
                &profile.id,
                &slot.id,
                check.ok,
                check.status,
                check.latency_ms,
            );
        }
        results.push(serde_json::json!({
            "slot_id": slot.id,
            "label": slot.label,
            "ok": check.ok,
            "status": check.status,
            "latency_ms": check.latency_ms,
            "message": check.message,
        }));
    }
    Json(serde_json::json!({ "ok": true, "results": results })).into_response()
}

async fn api_list_projects(State(app): State<App>) -> Response {
    let Ok(guard) = app.projects.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    Json(serde_json::json!({ "projects": guard.list() })).into_response()
}

#[derive(Deserialize)]
struct UpsertProjectInput {
    id: String,
    name: String,
    root: String,
}

async fn api_upsert_project(
    State(app): State<App>,
    Json(input): Json<UpsertProjectInput>,
) -> Response {
    let Ok(mut guard) = app.projects.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.upsert(input.id, input.name, PathBuf::from(input.root)) {
        Ok(item) => Json(serde_json::json!({ "ok": true, "project": item })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_delete_project(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let Ok(mut guard) = app.projects.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.remove(&input.id) {
        Ok(removed) => Json(serde_json::json!({ "ok": true, "removed": removed })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_list_devices(State(app): State<App>) -> Response {
    let Ok(guard) = app.devices.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    Json(guard.registry()).into_response()
}

#[derive(Deserialize)]
struct UpsertDeviceInput {
    id: String,
    name: String,
    #[serde(default)]
    transport: DeviceTransport,
    host: String,
    #[serde(default = "default_device_port")]
    port: u16,
    #[serde(default)]
    user: String,
    #[serde(default)]
    identity_file: String,
    #[serde(default)]
    default_dir: String,
}

fn default_device_port() -> u16 {
    22
}

async fn api_upsert_device(
    State(app): State<App>,
    Json(input): Json<UpsertDeviceInput>,
) -> Response {
    let Ok(mut guard) = app.devices.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let rec = DeviceRecord {
        id: input.id,
        name: input.name,
        transport: input.transport,
        host: input.host,
        port: input.port,
        user: input.user,
        identity_file: input.identity_file,
        default_dir: input.default_dir,
        status: DeviceStatus::Offline,
        remote_info: String::new(),
        last_error: String::new(),
        last_online: 0,
        cli_installed: false,
        cli_version: String::new(),
        logs: Vec::new(),
    };
    match guard.upsert(rec) {
        Ok(dev) => Json(serde_json::json!({ "ok": true, "device": dev })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

fn build_device_shell_command(dev: &DeviceRecord, remote_script: &str) -> tokio::process::Command {
    let mut cmd = match dev.transport {
        DeviceTransport::Ssh => {
            let mut c = zcode_tools::background_command("ssh");
            c.args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=8",
                "-o",
                "StrictHostKeyChecking=accept-new",
            ]);
            if !dev.identity_file.trim().is_empty() {
                c.args(["-i", dev.identity_file.trim()]);
            }
            c.args(["-p", &dev.port.to_string()]);
            let target = if dev.user.trim().is_empty() {
                dev.host.clone()
            } else {
                format!("{}@{}", dev.user.trim(), dev.host.trim())
            };
            c.arg(target);
            c.arg(remote_script);
            c
        }
        DeviceTransport::Wsl => {
            let mut c = zcode_tools::background_command("wsl");
            c.args(["-d", dev.host.trim(), "--", "sh", "-c", remote_script]);
            c
        }
        DeviceTransport::Docker => {
            let mut c = zcode_tools::background_command("docker");
            c.args(["exec", dev.host.trim(), "sh", "-c", remote_script]);
            c
        }
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd
}

const REMOTE_PROBE_SCRIPT: &str = concat!(
    "printf 'HOST=%s\\n' \"$(hostname 2>/dev/null || uname -n)\"; ",
    "printf 'OS=%s\\n' \"$(uname -sr 2>/dev/null || echo unknown)\"; ",
    "CLI_BIN=\"\"; ",
    "if command -v zcode-remote >/dev/null 2>&1; then CLI_BIN=\"$(command -v zcode-remote)\"; ",
    "elif [ -x \"$HOME/.local/bin/zcode-remote\" ]; then CLI_BIN=\"$HOME/.local/bin/zcode-remote\"; ",
    "elif [ -x \"/usr/local/bin/zcode-remote\" ]; then CLI_BIN=\"/usr/local/bin/zcode-remote\"; fi; ",
    "if [ -n \"$CLI_BIN\" ]; then printf 'CLI=%s\\n' \"$($CLI_BIN --version 2>/dev/null || echo zcode-remote)\"; else printf 'CLI=MISSING\\n'; fi"
);

const REMOTE_CLI_INSTALL_SCRIPT: &str = r#"set -e
mkdir -p "$HOME/.local/bin"
TARGET="$HOME/.local/bin/zcode-remote"
cat > "$TARGET" <<'ZCODE_REMOTE_EOF'
#!/usr/bin/env sh
set -eu
VERSION="zcode-remote 0.2.0"
CMD="${1:-help}"
shift || true
case "$CMD" in
  --version|-v|version)
    printf '%s\n' "$VERSION"
    ;;
  health)
    HOST="$(hostname 2>/dev/null || uname -n)"
    OS="$(uname -sr 2>/dev/null || echo unknown)"
    printf '{"ok":true,"version":"%s","hostname":"%s","os":"%s"}\n' "$VERSION" "$HOST" "$OS"
    ;;
  ls)
    DIR="${1:-$HOME}"
    ls -1A "$DIR"
    ;;
  read)
    cat "$1"
    ;;
  exec)
    DIR="$1"; shift
    cd "$DIR" && exec sh -c "$*"
    ;;
  *)
    printf '%s — ZCode Remote Access CLI\nUsage: zcode-remote [--version|health|ls <dir>|read <file>|exec <dir> <cmd>]\n' "$VERSION"
    ;;
esac
ZCODE_REMOTE_EOF
chmod +x "$TARGET"
if [ -w /usr/local/bin ]; then ln -sf "$TARGET" /usr/local/bin/zcode-remote 2>/dev/null || true; fi
"$TARGET" --version
"#;

async fn api_connect_device(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let dev = {
        let Ok(guard) = app.devices.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        guard.find(&input.id).cloned()
    };
    let Some(dev) = dev else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "Device not found" })),
        )
            .into_response();
    };

    let mut cmd = build_device_shell_command(&dev, REMOTE_PROBE_SCRIPT);

    let (ok, info, err, cli_ver) = match tokio::time::timeout(Duration::from_secs(12), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut host_part = String::new();
            let mut os_part = String::new();
            let mut cli_found: Option<String> = None;
            for line in stdout.lines().map(str::trim) {
                if let Some(v) = line.strip_prefix("HOST=") {
                    host_part = v.to_string();
                } else if let Some(v) = line.strip_prefix("OS=") {
                    os_part = v.to_string();
                } else if let Some(v) = line.strip_prefix("CLI=") {
                    if !v.is_empty() && v != "MISSING" {
                        cli_found = Some(v.to_string());
                    }
                }
            }
            let summary = [host_part, os_part]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            (
                true,
                if summary.is_empty() { "Online".into() } else { summary },
                String::new(),
                Some(cli_found),
            )
        }
        Ok(Ok(out)) => {
            let e = String::from_utf8_lossy(&out.stderr).trim().to_string();
            (
                false,
                String::new(),
                if e.is_empty() {
                    format!("Exited with status {}", out.status.code().unwrap_or(-1))
                } else {
                    e.chars().take(260).collect()
                },
                None,
            )
        }
        Ok(Err(e)) => (false, String::new(), e.to_string(), None),
        Err(_) => (false, String::new(), "Connection timed out (12s)".into(), None),
    };

    let Ok(mut guard) = app.devices.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.record_probe_with_cli(&dev.id, ok, info, err, cli_ver) {
        Ok(updated) => Json(serde_json::json!({ "ok": ok, "device": updated })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_install_device_cli(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let dev = {
        let Ok(guard) = app.devices.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        guard.find(&input.id).cloned()
    };
    let Some(dev) = dev else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "Device not found" })),
        )
            .into_response();
    };

    let mut cmd = build_device_shell_command(&dev, REMOTE_CLI_INSTALL_SCRIPT);
    let (ok, ver, err) = match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let v = String::from_utf8_lossy(&out.stdout)
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("zcode-remote 0.2.0")
                .to_string();
            (true, v, String::new())
        }
        Ok(Ok(out)) => {
            let e = String::from_utf8_lossy(&out.stderr).trim().to_string();
            (
                false,
                String::new(),
                if e.is_empty() {
                    format!("CLI install exited with status {}", out.status.code().unwrap_or(-1))
                } else {
                    e.chars().take(260).collect()
                },
            )
        }
        Ok(Err(e)) => (false, String::new(), e.to_string()),
        Err(_) => (false, String::new(), "CLI installation timed out (20s)".into()),
    };

    let Ok(mut guard) = app.devices.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.record_cli_install(&dev.id, ok, ver, err) {
        Ok(updated) => Json(serde_json::json!({ "ok": ok, "device": updated })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_disconnect_device(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let Ok(mut guard) = app.devices.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.disconnect(&input.id) {
        Ok(updated) => Json(serde_json::json!({ "ok": true, "device": updated })).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_delete_device(State(app): State<App>, Json(input): Json<IdInput>) -> Response {
    let Ok(mut guard) = app.devices.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.remove(&input.id) {
        Ok(removed) => Json(serde_json::json!({ "ok": true, "removed": removed })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DeviceSettingsInput {
    auto_reconnect: bool,
}

async fn api_device_settings(
    State(app): State<App>,
    Json(input): Json<DeviceSettingsInput>,
) -> Response {
    let Ok(mut guard) = app.devices.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.set_auto_reconnect(input.auto_reconnect) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TerminalInfoQuery {
    project: String,
}

fn resolve_terminal_dir(app: &App, project_id: &str, requested_cwd: &str) -> PathBuf {
    if !requested_cwd.trim().is_empty() {
        let p = PathBuf::from(requested_cwd.trim());
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(guard) = app.projects.lock()
        && let Some(custom) = guard.find(project_id)
        && custom.root.is_dir()
    {
        return custom.root.clone();
    }
    if let Some(builtin) = files::project(project_id) {
        let cand = app.root.join(builtin.root);
        if cand.is_dir() {
            return cand;
        }
    }
    app.root.as_ref().clone()
}

fn terminal_prompt_prefix(cwd: &Path) -> (String, String) {
    let shell = if cfg!(windows) { "cmd" } else { "bash" }.to_string();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".into());
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .or_else(|_| fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
        .unwrap_or_else(|_| "local".into());
    let dir_name = cwd
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("~")
        .to_string();
    let prompt = if cfg!(windows) {
        format!("{}> ", cwd.display())
    } else {
        format!("{user}@{host}:{dir_name}# ")
    };
    (shell, prompt)
}

async fn api_terminal_info(
    State(app): State<App>,
    Query(q): Query<TerminalInfoQuery>,
) -> Response {
    let cwd = resolve_terminal_dir(&app, &q.project, "");
    let (shell, prompt) = terminal_prompt_prefix(&cwd);
    let tab_name = cwd
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shell")
        .to_string();
    Json(serde_json::json!({
        "shell": shell,
        "cwd": cwd.display().to_string(),
        "tab": tab_name,
        "prompt": prompt,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct TerminalExecInput {
    command: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    project: String,
}

async fn api_terminal_exec(
    State(app): State<App>,
    Json(input): Json<TerminalExecInput>,
) -> Response {
    let cmd_str = input.command.trim();
    let mut cwd = resolve_terminal_dir(&app, &input.project, &input.cwd);
    if cmd_str.is_empty() {
        let (_, prompt) = terminal_prompt_prefix(&cwd);
        return Json(serde_json::json!({
            "ok": true, "code": 0, "stdout": "", "stderr": "",
            "cwd": cwd.display().to_string(), "prompt": prompt
        }))
        .into_response();
    }

    // Handle standalone `cd <path>` so working directory persists across commands
    if let Some(rest) = cmd_str.strip_prefix("cd").filter(|r| r.is_empty() || r.starts_with(char::is_whitespace)) {
        let target_str = rest.trim().trim_matches('"').trim_matches('\'');
        let next = if target_str.is_empty() || target_str == "~" {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)
                .unwrap_or_else(|| cwd.clone())
        } else {
            let p = PathBuf::from(target_str);
            if p.is_absolute() { p } else { cwd.join(p) }
        };
        match next.canonicalize() {
            Ok(canon) if canon.is_dir() => {
                cwd = canon;
                let (_, prompt) = terminal_prompt_prefix(&cwd);
                let tab = cwd.file_name().and_then(|s| s.to_str()).unwrap_or("shell").to_string();
                return Json(serde_json::json!({
                    "ok": true, "code": 0, "stdout": "", "stderr": "",
                    "cwd": cwd.display().to_string(), "tab": tab, "prompt": prompt
                }))
                .into_response();
            }
            _ => {
                let (_, prompt) = terminal_prompt_prefix(&cwd);
                return Json(serde_json::json!({
                    "ok": false, "code": 1, "stdout": "",
                    "stderr": format!("cd: no such directory: {target_str}\n"),
                    "cwd": cwd.display().to_string(), "prompt": prompt
                }))
                .into_response();
            }
        }
    }

    let mut cmd = if cfg!(windows) {
        let mut c = zcode_tools::background_command("cmd");
        c.args(["/C", cmd_str]);
        c
    } else {
        let mut c = zcode_tools::background_command("sh");
        c.args(["-c", cmd_str]);
        c
    };
    cmd.current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let (_, prompt) = terminal_prompt_prefix(&cwd);
    match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(out)) => {
            let mut stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let mut stderr = String::from_utf8_lossy(&out.stderr).to_string();
            if stdout.len() > 32 * 1024 {
                stdout.truncate(32 * 1024);
                stdout.push_str("\n... [truncated]");
            }
            if stderr.len() > 16 * 1024 {
                stderr.truncate(16 * 1024);
                stderr.push_str("\n... [truncated]");
            }
            Json(serde_json::json!({
                "ok": out.status.success(),
                "code": out.status.code().unwrap_or(-1),
                "stdout": stdout,
                "stderr": stderr,
                "cwd": cwd.display().to_string(),
                "prompt": prompt,
            }))
            .into_response()
        }
        Ok(Err(e)) => Json(serde_json::json!({
            "ok": false, "code": -1, "stdout": "", "stderr": format!("{e}\n"),
            "cwd": cwd.display().to_string(), "prompt": prompt
        }))
        .into_response(),
        Err(_) => Json(serde_json::json!({
            "ok": false, "code": 124, "stdout": "", "stderr": "Command timed out (30s)\n",
            "cwd": cwd.display().to_string(), "prompt": prompt
        }))
        .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Workspace Files, Git Review, Task Fork, and Composer Suggest APIs
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

fn resolve_workspace_path(root: &std::path::Path, rel: &str) -> Result<std::path::PathBuf, &'static str> {
    let trimmed = rel.trim().trim_start_matches('/').trim_start_matches('\\');
    let candidate = if trimmed.is_empty() {
        root.to_path_buf()
    } else {
        root.join(trimmed)
    };
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_target = std::fs::canonicalize(&candidate).map_err(|_| "path not found")?;
    if !canon_target.starts_with(&canon_root) {
        return Err("path outside workspace");
    }
    Ok(canon_target)
}

async fn api_workspace_files(
    State(app): State<App>,
    Query(q): Query<PathQuery>,
) -> Response {
    let root = (*app.root).clone();
    let rel = q.path.clone();
    match tokio::task::spawn_blocking(move || {
        let dir = resolve_workspace_path(&root, &rel)?;
        let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let read_dir = std::fs::read_dir(&dir).map_err(|_| "cannot read directory")?;
        let mut entries: Vec<serde_json::Value> = Vec::new();
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if matches!(name.as_str(), ".git" | "target" | "node_modules" | ".state") {
                continue;
            }
            let path = entry.path();
            let meta = entry.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let rel_path = path
                .strip_prefix(&canon_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            entries.push(serde_json::json!({
                "name": name,
                "path": rel_path,
                "is_dir": is_dir,
                "size": size,
            }));
        }
        entries.sort_by(|a, b| {
            let ad = a["is_dir"].as_bool().unwrap_or(false);
            let bd = b["is_dir"].as_bool().unwrap_or(false);
            bd.cmp(&ad).then_with(|| {
                let an = a["name"].as_str().unwrap_or("").to_lowercase();
                let bn = b["name"].as_str().unwrap_or("").to_lowercase();
                an.cmp(&bn)
            })
        });
        Ok::<_, &'static str>(serde_json::json!({
            "root": canon_root.display().to_string(),
            "path": rel,
            "entries": entries,
        }))
    })
    .await
    {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(msg)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": msg }))).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": "task failed" }))).into_response(),
    }
}

async fn api_workspace_file(
    State(app): State<App>,
    Query(q): Query<PathQuery>,
) -> Response {
    let root = (*app.root).clone();
    let rel = q.path.clone();
    match tokio::task::spawn_blocking(move || {
        let target = resolve_workspace_path(&root, &rel)?;
        if target.is_dir() {
            return Err("target is a directory");
        }
        let bytes = std::fs::read(&target).map_err(|_| "cannot read file")?;
        let truncated = bytes.len() > 256 * 1024;
        let slice = if truncated { &bytes[..256 * 1024] } else { &bytes[..] };
        let content = String::from_utf8_lossy(slice).to_string();
        Ok::<_, &'static str>(serde_json::json!({
            "path": rel,
            "size": bytes.len(),
            "truncated": truncated,
            "content": content,
        }))
    })
    .await
    {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(msg)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": msg }))).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": "task failed" }))).into_response(),
    }
}

async fn api_workspace_review(State(app): State<App>) -> Response {
    let cwd = (*app.root).clone();
    let branch_out = zcode_tools::background_command("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(&cwd)
        .output()
        .await;
    let branch = match branch_out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    };
    let status_out = zcode_tools::background_command("git")
        .args(["status", "--short"])
        .current_dir(&cwd)
        .output()
        .await;
    let mut files = Vec::new();
    if let Ok(o) = status_out
        && o.status.success()
    {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            if line.len() >= 3 {
                let code = line[..2].trim().to_string();
                let path = line[3..].trim().to_string();
                files.push(serde_json::json!({ "status": code, "path": path }));
            }
        }
    }
    let diff_out = zcode_tools::background_command("git")
        .args(["diff", "--no-color"])
        .current_dir(&cwd)
        .output()
        .await;
    let mut diff = match diff_out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => String::new(),
    };
    if diff.is_empty() {
        let cached_out = zcode_tools::background_command("git")
            .args(["diff", "--cached", "--no-color"])
            .current_dir(&cwd)
            .output()
            .await;
        if let Ok(o) = cached_out
            && o.status.success()
        {
            diff = String::from_utf8_lossy(&o.stdout).to_string();
        }
    }
    if diff.len() > 128 * 1024 {
        diff.truncate(128 * 1024);
        diff.push_str("\n... [diff truncated]");
    }
    Json(serde_json::json!({
        "branch": branch,
        "files": files,
        "diff": diff,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ForkRequest {
    task_id: u64,
    #[serde(default)]
    up_to_index: Option<usize>,
}

async fn api_fork_task(
    State(app): State<App>,
    Json(req): Json<ForkRequest>,
) -> Response {
    let store = app.store.clone();
    match blocking(move || {
        store
            .lock()
            .map_err(|_| Failure::Storage)?
            .update_with(|ws| ws.fork_task(req.task_id, req.up_to_index))
    })
    .await
    {
        Ok(new_id) => Json(serde_json::json!({ "ok": true, "id": new_id })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": format!("{e:?}") })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
struct SuggestQuery {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    q: String,
}

fn collect_files_recursive(
    root: &std::path::Path,
    dir: &std::path::Path,
    q: &str,
    depth: usize,
    out: &mut Vec<serde_json::Value>,
) {
    if depth > 4 || out.len() >= 40 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        if out.len() >= 40 {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), ".git" | "target" | "node_modules" | ".state") {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(root, &path, q, depth + 1, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if q.is_empty() || rel.to_lowercase().contains(q) {
                out.push(serde_json::json!({
                    "label": name,
                    "value": format!("@{rel}"),
                    "detail": rel,
                    "kind": "file",
                }));
            }
        }
    }
}

async fn api_composer_suggest(
    State(app): State<App>,
    Query(query): Query<SuggestQuery>,
) -> Response {
    let root = (*app.root).clone();
    let kind = query.kind.clone();
    let needle = query.q.trim().to_lowercase();
    let items = tokio::task::spawn_blocking(move || {
        let mut out: Vec<serde_json::Value> = Vec::new();
        match kind.as_str() {
            "files" => {
                collect_files_recursive(&root, &root, &needle, 0, &mut out);
            }
            "commands" => {
                let builtins = [
                    ("/plan", "Сначала составить план и согласовать изменения"),
                    ("/goal", "Автономный цикл до полного выполнения цели"),
                    ("/compact", "Сжать историю диалога для экономии контекста"),
                    ("/review", "Проверить текущие git-изменения и предложить правки"),
                    ("/clear", "Начать чистую задачу"),
                ];
                for (cmd, desc) in builtins {
                    if needle.is_empty() || cmd.to_lowercase().contains(&needle) || desc.to_lowercase().contains(&needle) {
                        out.push(serde_json::json!({
                            "label": cmd,
                            "value": format!("{cmd} "),
                            "detail": desc,
                            "kind": "command",
                        }));
                    }
                }
                let cmd_dir = root.join(".zcode").join("commands");
                if let Ok(rd) = std::fs::read_dir(&cmd_dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.extension().and_then(|e| e.to_str()) == Some("md")
                            && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                        {
                            let cmd = format!("/{stem}");
                            if needle.is_empty() || cmd.to_lowercase().contains(&needle) {
                                out.push(serde_json::json!({
                                    "label": cmd,
                                    "value": format!("{cmd} "),
                                    "detail": "Пользовательская команда (.zcode/commands)",
                                    "kind": "command",
                                }));
                            }
                        }
                    }
                }
            }
            "skills" => {
                let mut dirs = vec![root.join(".zcode").join("skills")];
                if let Ok(home) = std::env::var("HOME") {
                    dirs.push(std::path::PathBuf::from(home).join(".zcode").join("skills"));
                }
                for dir in dirs {
                    if let Ok(rd) = std::fs::read_dir(&dir) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            if p.is_dir() && p.join("SKILL.md").is_file()
                                && let Some(name) = p.file_name().and_then(|s| s.to_str())
                                && (needle.is_empty() || name.to_lowercase().contains(&needle))
                            {
                                out.push(serde_json::json!({
                                    "label": format!("${name}"),
                                    "value": format!("${name} "),
                                    "detail": p.join("SKILL.md").display().to_string(),
                                    "kind": "skill",
                                }));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        out
    })
    .await
    .unwrap_or_default();
    Json(serde_json::json!({ "items": items })).into_response()
}

#[derive(Deserialize)]
struct PrioritiesInput {
    priorities: std::collections::BTreeMap<String, Vec<String>>,
}

async fn api_set_model_priorities(
    State(app): State<App>,
    Json(input): Json<PrioritiesInput>,
) -> Response {
    let Ok(mut guard) = app.providers.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match guard.set_model_priorities(input.priorities) {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "model_priorities": guard.registry().model_priorities,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}


// === Core Subsystem API Handlers ===

async fn api_list_approvals(State(app): State<App>) -> Response {
    let pending = app.runtime.approval().pending_requests();
    Json(serde_json::json!({ "ok": true, "pending": pending })).into_response()
}

#[derive(Deserialize)]
struct ApproveInput {
    request_id: String,
    #[serde(default)]
    decision: String, // "allow" | "allow_session" | "deny"
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    reason: Option<String>,
}

async fn api_approve_run(
    State(app): State<App>,
    AxumPath(_run_id): AxumPath<u64>,
    Json(input): Json<ApproveInput>,
) -> Response {
    use zcode_tools::approval::ApprovalDecision;
    let dec = match input.decision.trim().to_ascii_lowercase().as_str() {
        "allow" | "allow_once" => ApprovalDecision::AllowOnce,
        "allow_session" | "allow_session_for_tool" => {
            ApprovalDecision::AllowSessionForTool(input.tool_name)
        }
        _ => ApprovalDecision::Deny(input.reason),
    };
    let resolved = app.runtime.approval().resolve(&input.request_id, dec);
    Json(serde_json::json!({ "ok": resolved })).into_response()
}

async fn api_rollback_checkpoint() -> Response {
    (StatusCode::CONFLICT,Json(serde_json::json!({"ok":false,"error":"Use the revision-checked session rollback"}))).into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UsageQuery {
    period: u32,
}

async fn api_usage_report(
    State(app): State<App>,
    Query(q): Query<UsageQuery>,
) -> Response {
    use zcode_core::usage_analytics::{UsageRecord, compute_usage_report};
    let period = if q.period == 30 { 30 } else { 7 };
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let snap = match app.store.lock() {
        Ok(g) => g.snapshot(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut records = Vec::new();
    for task in &snap.tasks {
        for msg in &task.messages {
            if let Some(u) = msg.usage {
                records.push(UsageRecord {
                    timestamp_secs: msg.created,
                    task_id: task.id,
                    model: msg.model.clone(),
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    duration_secs: 0,
                });
            }
        }
    }
    let report = compute_usage_report(&records, now_secs, period);
    Json(serde_json::json!({ "ok": true, "period_days": period, "report": report })).into_response()
}

async fn api_list_archives(State(app): State<App>) -> Response {
    let snap = match app.store.lock() {
        Ok(g) => g.snapshot(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let archived: Vec<serde_json::Value> = snap
        .tasks
        .iter()
        .filter(|t| t.archived)
        .map(|t| {
            serde_json::json!({
                "id": t.id,
                "title": t.title,
                "project": t.project,
                "updated": t.updated(),
                "messages": t.messages.len(),
            })
        })
        .collect();
    Json(serde_json::json!({ "ok": true, "tasks": archived })).into_response()
}

#[derive(Deserialize)]
struct AutoArchiveInput {
    retention_days: u32,
}

async fn api_auto_archive(
    State(app): State<App>,
    Json(input): Json<AutoArchiveInput>,
) -> Response {
    use zcode_core::usage_analytics::select_tasks_to_auto_archive;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let Ok(mut store) = app.store.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let snap = store.snapshot();
    let tuples: Vec<(u64, u64, bool, bool)> = snap
        .tasks
        .iter()
        .map(|t| (t.id, t.updated(), t.pinned, t.archived))
        .collect();
    drop(snap);
    let ids = select_tasks_to_auto_archive(&tuples, now_secs, input.retention_days);
    let mut archived_count = 0usize;
    for id in &ids {
        if store
            .update(|w| {
                w.change(Change {
                    id: *id,
                    action: "archive".into(),
                    title: String::new(),
                })
            })
            .is_ok()
        {
            archived_count += 1;
        }
    }
    Json(serde_json::json!({ "ok": true, "archived_count": archived_count, "ids": ids }))
        .into_response()
}

async fn api_clear_archives(State(app): State<App>) -> Response {
    let Ok(mut store) = app.store.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let ids: Vec<u64> = store
        .snapshot()
        .tasks
        .iter()
        .filter(|t| t.archived)
        .map(|t| t.id)
        .collect();
    let mut deleted = 0usize;
    for id in ids {
        if store
            .update(|w| {
                w.change(Change {
                    id,
                    action: "delete".into(),
                    title: String::new(),
                })
            })
            .is_ok()
        {
            deleted += 1;
        }
    }
    Json(serde_json::json!({ "ok": true, "deleted": deleted })).into_response()
}

async fn api_list_mcp(State(app): State<App>) -> Response {
    use zcode_tools::mcp_client::McpStore;
    let store = match McpStore::default_user_store() {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
    };
    match store.load().await {
        Ok(cfg) => {
            let tools = app.runtime.mcp().list_tools().await;
            Json(serde_json::json!({ "ok": true, "config": cfg, "tools": tools })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_save_mcp(State(app): State<App>, Json(body): Json<serde_json::Value>) -> Response {
    use zcode_tools::mcp_client::McpStore;
    let raw = match serde_json::to_string(&body) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let cfg = match McpStore::parse_flexible(&raw) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
    };
    let store = match McpStore::default_user_store() {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
    };
    if let Err(e) = store.save(&cfg).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response();
    }
    app.runtime.mcp().reload_config(cfg.clone()).await;
    Json(serde_json::json!({ "ok": true, "config": cfg })).into_response()
}

async fn api_reload_mcp(State(app): State<App>) -> Response {
    match app.runtime.reload_mcp_from_store().await {
        Ok(()) => {
            let tools = app.runtime.mcp().list_tools().await;
            Json(serde_json::json!({ "ok": true, "tools": tools })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

fn capabilities_for_app(app: &App) -> zcode_tools::capabilities_store::CapabilitiesStore {
    zcode_tools::capabilities_store::CapabilitiesStore::with_default_global((*app.root).clone())
}

async fn api_list_skills(State(app): State<App>) -> Response {
    let store = capabilities_for_app(&app);
    match store.list_skills().await {
        Ok(skills) => Json(serde_json::json!({ "ok": true, "skills": skills })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SaveSkillInput {
    #[serde(default)]
    scope: zcode_tools::capabilities_store::CapabilityScope,
    slug: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    body: String,
}

async fn api_save_skill(State(app): State<App>, Json(input): Json<SaveSkillInput>) -> Response {
    let store = capabilities_for_app(&app);
    match store
        .save_skill(input.scope, &input.slug, &input.name, &input.description, &input.body)
        .await
    {
        Ok(skill) => Json(serde_json::json!({ "ok": true, "skill": skill })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteSlugInput {
    #[serde(default)]
    scope: zcode_tools::capabilities_store::CapabilityScope,
    slug: String,
}

async fn api_delete_skill(State(app): State<App>, Json(input): Json<DeleteSlugInput>) -> Response {
    let store = capabilities_for_app(&app);
    match store.delete_skill(input.scope, &input.slug).await {
        Ok(deleted) => Json(serde_json::json!({ "ok": true, "deleted": deleted })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_list_commands(State(app): State<App>) -> Response {
    let store = capabilities_for_app(&app);
    match store.list_commands().await {
        Ok(commands) => Json(serde_json::json!({ "ok": true, "commands": commands })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SaveCommandsInput {
    #[serde(default)]
    scope: zcode_tools::capabilities_store::CapabilityScope,
    commands: Vec<zcode_tools::capabilities_store::CommandSpec>,
}

async fn api_save_commands(
    State(app): State<App>,
    Json(input): Json<SaveCommandsInput>,
) -> Response {
    let store = capabilities_for_app(&app);
    match store.save_commands(input.scope, &input.commands).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_list_hooks(State(app): State<App>) -> Response {
    let store = capabilities_for_app(&app);
    match store.list_hooks().await {
        Ok(hooks) => Json(serde_json::json!({ "ok": true, "hooks": hooks })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SaveHooksInput {
    #[serde(default)]
    scope: zcode_tools::capabilities_store::CapabilityScope,
    hooks: Vec<zcode_tools::capabilities_store::HookSpec>,
}

async fn api_save_hooks(State(app): State<App>, Json(input): Json<SaveHooksInput>) -> Response {
    let store = capabilities_for_app(&app);
    match store.save_hooks(input.scope, &input.hooks).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_list_memory(State(app): State<App>) -> Response {
    let store = capabilities_for_app(&app);
    match store.list_memories().await {
        Ok(files) => Json(serde_json::json!({ "ok": true, "files": files })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SaveMemoryInput {
    name: String,
    content: String,
}

async fn api_save_memory(State(app): State<App>, Json(input): Json<SaveMemoryInput>) -> Response {
    let store = capabilities_for_app(&app);
    match store.write_memory(&input.name, &input.content).await {
        Ok(entry) => Json(serde_json::json!({ "ok": true, "file": entry })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteMemoryInput {
    name: String,
}

async fn api_delete_memory(
    State(app): State<App>,
    Json(input): Json<DeleteMemoryInput>,
) -> Response {
    let store = capabilities_for_app(&app);
    match store.delete_memory(&input.name).await {
        Ok(deleted) => Json(serde_json::json!({ "ok": true, "deleted": deleted })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

async fn api_list_subagents(State(app): State<App>) -> Response {
    let profiles = app.runtime.subagents().list_profiles();
    let active = app.runtime.subagents().active_count();
    Json(serde_json::json!({ "ok": true, "active_count": active, "profiles": profiles }))
        .into_response()
}
