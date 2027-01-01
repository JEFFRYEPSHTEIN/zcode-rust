//! Serves the original `@zcode/web` build (`packages/web/dist`) and the
//! minimal bootstrap the unmodified SPA expects: `GET /api/server-info` and
//! the VS Code-style binary channel RPC over `WebSocket /ws`.
//!
//! The wire protocol is ported 1:1 from `.zcode-src/packages/rpc/src/`
//! (`protocol.ts`, `serialization.ts`, `channels.shared.ts`,
//! `channelServer.ts`) so the untouched frontend treats this server as a
//! regular ZCode host.

use crate::{
    agent_bridge::AgentBridge,
    capabilities_rpc::{
        FileWatcherRegistry, TerminalEvent, TerminalManager, handle_commands, handle_hooks,
        handle_memory, handle_skills, handle_usage_stats,
    },
    oauth_rpc::OAuthManager,
    project_store::ProjectStore,
    provider_store::ProviderStore,
    rpc_stubs::{Stub, log_unknown, stub_call},
    setting_store::SettingStore,
    vql::{TYPE_UNDEFINED, serialize, serialize_into, vql_read},
};
use axum::{
    extract::{
        Request,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
#[cfg(feature = "http-compression")]
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use zcode_core::{ProviderStore as CoreProviderStore, Store};
use zcode_runtime::AgentRuntime;

const PROTOCOL_MESSAGE_REGULAR: u8 = 1;
const HEADER_SIZE: usize = 13;
const REQUEST_PROMISE: u64 = 100;
const REQUEST_PROMISE_CANCEL: u64 = 101;
const REQUEST_EVENT_LISTEN: u64 = 102;
const REQUEST_EVENT_DISPOSE: u64 = 103;
const RESPONSE_INITIALIZE: u64 = 200;
const RESPONSE_PROMISE_SUCCESS: u64 = 201;
const RESPONSE_PROMISE_ERROR: u64 = 202;
const RESPONSE_EVENT_FIRE: u64 = 204;

#[derive(Clone)]
struct WebState {
    groups_changed: tokio::sync::broadcast::Sender<()>,
    workspace: PathBuf,
    version: &'static str,
    providers: Arc<ProviderStore>,
    settings: Arc<SettingStore>,
    projects: Arc<ProjectStore>,
    store: Arc<Mutex<Store>>,
    agent: Arc<AgentBridge>,
    runtime: Option<AgentRuntime>,
    llm: zcode_llm::LlmClient,
    terminals: Arc<TerminalManager>,
    file_watchers: Arc<FileWatcherRegistry>,
    oauth: Arc<OAuthManager>,
}

/// Backwards-compatible router builder for callers and tests that pass only
/// `providers`. Production wiring uses [`web_router_with_stores`].
pub fn web_router(
    dist: PathBuf,
    workspace: PathBuf,
    version: &'static str,
    providers: Arc<ProviderStore>,
) -> axum::Router {
    let fallback_state_dir = workspace.join(".zcode-web-state");
    let settings = Arc::new(
        SettingStore::open(&fallback_state_dir)
            .expect("failed to initialize fallback SettingStore"),
    );
    let projects = Arc::new(
        ProjectStore::open(&fallback_state_dir, workspace.clone())
            .expect("failed to initialize fallback ProjectStore"),
    );
    let store = Arc::new(Mutex::new(
        Store::open(&fallback_state_dir).expect("failed to initialize fallback Store"),
    ));
    web_router_with_stores(
        dist, workspace, version, providers, settings, projects, store, None, None,
    )
}

/// Build the router that serves the SPA, `/api/server-info` and `/ws` backed
/// by real persistent stores and live `AgentRuntime` V4 bridge.
#[allow(clippy::too_many_arguments)]
pub fn web_router_with_stores(
    dist: PathBuf,
    workspace: PathBuf,
    version: &'static str,
    providers: Arc<ProviderStore>,
    settings: Arc<SettingStore>,
    projects: Arc<ProjectStore>,
    store: Arc<Mutex<Store>>,
    core_providers: Option<Arc<Mutex<CoreProviderStore>>>,
    runtime: Option<AgentRuntime>,
) -> axum::Router {
    let index = dist.join("index.html");
    let assets = ServeDir::new(&dist)
        .precompressed_br()
        .precompressed_gzip()
        .fallback(ServeFile::new(index));

    let agent = AgentBridge::new(
        workspace.clone(),
        store.clone(),
        providers.clone(),
        core_providers,
        projects.clone(),
        runtime.clone(),
    );

    let oauth_state_dir = runtime
        .as_ref()
        .map(|r| r.state_path().to_path_buf())
        .unwrap_or_else(|| workspace.join(".zcode-web-state"));
    let info_workspace = workspace.clone();
    let ws_state = WebState {
        groups_changed: tokio::sync::broadcast::channel(16).0,
        workspace,
        version,
        providers,
        settings,
        projects,
        store,
        agent,
        runtime,
        llm: zcode_llm::LlmClient::new(),
        terminals: Arc::new(TerminalManager::new()),
        file_watchers: Arc::new(FileWatcherRegistry::new()),
        oauth: Arc::new(OAuthManager::new(oauth_state_dir.clone())),
    };
    let session_read = ws_state.clone();
    let session_write = ws_state.clone();
    let oauth_cb_state = ws_state.clone();
    let oauth_status_state = ws_state.clone();
    let agent_logs_dir = oauth_state_dir.clone();
    let router = axum::Router::new()
        .route(
            "/api/agent/logs",
            get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let dir = agent_logs_dir.clone();
                    async move {
                        let tail = q
                            .get("tail")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(200);
                        let task_id = q.get("taskId").and_then(|s| s.parse::<u64>().ok());
                        let run_id = q.get("runId").and_then(|s| s.parse::<u64>().ok());
                        let kind = q.get("kind").map(String::as_str);
                        let entries = zcode_runtime::agent_log::AgentLog::read_tail(
                            &dir, tail, task_id, run_id, kind,
                        );
                        axum::Json(json!({
                            "ok": true,
                            "path": dir.join(zcode_runtime::agent_log::AGENT_LOG_FILE).display().to_string(),
                            "count": entries.len(),
                            "entries": entries,
                        }))
                    }
                },
            ),
        )
        .route(
            "/api/oauth/status",
            get(move || {
                let st = oauth_status_state.clone();
                async move { axum::Json(st.oauth.safe_status_json()) }
            }),
        )
        .route(
            "/api/oauth/openrouter/callback",
            get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let st = oauth_cb_state.clone();
                    async move {
                        let code = q.get("code").map(String::as_str).unwrap_or("");
                        let state_param = q.get("state").map(String::as_str);
                        let (status, html) = match st
                            .oauth
                            .complete_openrouter_callback(code, state_param, &st.providers)
                            .await
                        {
                            Ok(sess) => (
                                axum::http::StatusCode::OK,
                                format!(
                                    "<!doctype html><html><body style='background:#161616;color:#eee;font-family:system-ui;padding:40px'>\
                                     <h2>ZCode connected to {}</h2><p>API key saved securely. You can close this tab and return to ZCode.</p></body></html>",
                                    sess.user_info.display_name
                                ),
                            ),
                            Err(err) => (
                                axum::http::StatusCode::BAD_REQUEST,
                                format!(
                                    "<!doctype html><html><body style='background:#161616;color:#f87171;font-family:system-ui;padding:40px'>\
                                     <h2>OAuth callback failed</h2><p>{err}</p></body></html>"
                                ),
                            ),
                        };
                        (
                            status,
                            [(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"))],
                            html,
                        )
                    }
                },
            ),
        )
        .route(
            "/api/agent-session",
            get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    session_request(
                        session_read.clone(),
                        q.get("taskId").cloned().unwrap_or_default(),
                        None,
                    )
                },
            )
            .post(move |axum::Json(v): axum::Json<Value>| {
                session_request(
                    session_write.clone(),
                    v["taskId"].as_str().unwrap_or_default().into(),
                    Some(v),
                )
            }),
        )
        .route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let state = ws_state.clone();
                async move { upgrade_ws(ws, state) }
            }),
        )
        .route(
            "/api/server-info",
            get(move || {
                let workspace = info_workspace.clone();
                async move { server_info(workspace, version) }
            }),
        )
        .fallback_service(assets)
        .layer(middleware::from_fn(asset_cache_headers));
    #[cfg(feature = "http-compression")]
    let router = router.layer(CompressionLayer::new());
    router
}

async fn session_request(state: WebState, id: String, action: Option<Value>) -> Response {
    let response=tokio::task::spawn_blocking(move||{
        let idle=json!({"status":"idle","step":0,"runId":0,"revision":0,"estimated":true,"phases":[],"checkpoints":[]});
        if id=="@run-budget" {
            let rt=state.runtime.ok_or_else(||"Нет среды выполнения".to_string())?;
            if let Some(input)=action {
                let value=input["tokens"].as_u64().filter(|n| *n<=1_000_000_000).ok_or("Недопустимый бюджет")?;
                zcode_core::state::write_atomic(&rt.state_path().join("run-budget.json"),value.to_string().as_bytes()).map_err(|e|e.to_string())?;
            }
            return Ok(json!({"tokens":rt.run_budget()}))
        }
        let Some(tid)=state.projects.core_task_id_for_session(&id).filter(|tid|state.projects.session_id_for_task(*tid)==id) else {
            return if action.is_none(){Ok(idle)}else{Err("Задача не найдена".into())}
        };
        let Some(rt)=state.runtime else{return Ok(idle)};
        rt.session_api(tid,action)
    }).await.unwrap_or_else(|_|Err("Сбой хранилища".into()));
    let mut res = match response {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => (
            axum::http::StatusCode::CONFLICT,
            axum::Json(json!({"error":e})),
        )
            .into_response(),
    };
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn asset_cache_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let mut res = next.run(req).await;
    if res.status().is_success() && !res.headers().contains_key(header::CACHE_CONTROL) {
        if path.starts_with("/assets/") {
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        } else if path == "/" || path == "/index.html" {
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        }
    }
    res
}

// ---------------------------------------------------------------------------
// GET /api/server-info — ServerRemoteInfo schema from packages/shared.
// ---------------------------------------------------------------------------

fn server_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(7);
        format!("zcode-rust-{seed:08x}")
    })
}

fn server_info(workspace: PathBuf, version: &'static str) -> Response {
    let body = json!({
        "serverId": server_id(),
        "name": "ZCode Rust",
        "version": version,
        "protocolVersion": 1,
        "authRequired": false,
        "workspaces": [{ "path": workspace.to_string_lossy() }],
        "identity": {
            "osUser": os_user(),
            "hostname": hostname(),
        },
        "capabilities": {
            "desktopContinuous": true,
            "websocketRpc": true,
            "virtualProjects": true,
        },
        "migration": { "failedPathCount": 0 },
    });
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body.to_string(),
    )
        .into_response()
}

fn os_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user".to_owned())
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_owned())
}

// ---------------------------------------------------------------------------
// WebSocket /ws — SocketProtocol framing + Channel RPC stubs.
// ---------------------------------------------------------------------------

fn upgrade_ws(ws: WebSocketUpgrade, state: WebState) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: WebState) {
    let (mut sink, mut stream) = socket.split();

    // ChannelServer constructor: the host always greets the client with an
    // Initialize frame — serialize([200]) followed by serialize(undefined),
    // matching channelServer.send's header+body pair (protocol.ts framing).
    let mut body = serialize(&json!([RESPONSE_INITIALIZE]));
    body.push(TYPE_UNDEFINED);
    let mut frame = Vec::new();
    write_frame(&mut frame, PROTOCOL_MESSAGE_REGULAR, &body);
    if sink.send(Message::Binary(frame.into())).await.is_err() {
        return;
    }

    let mut buffer: Vec<u8> = Vec::new();
    let mut listeners: HashMap<u64, (String, String, Option<Value>)> = HashMap::new();
    let mut outbound_rx = state.agent.subscribe_outbound();
    let mut terminal_rx = state.terminals.subscribe();
    let mut groups_rx = state.groups_changed.subscribe();

    loop {
        tokio::select! {
            incoming = stream.next() => {
                let Some(Ok(msg)) = incoming else {
                    return;
                };
                match msg {
                    Message::Binary(data) => {
                        buffer.extend_from_slice(&data);
                        let mut replies: Vec<Vec<u8>> = Vec::new();
                        loop {
                            if buffer.len() < HEADER_SIZE {
                                break;
                            }
                            let kind = buffer[0];
                            let length =
                                u32::from_be_bytes([buffer[9], buffer[10], buffer[11], buffer[12]]) as usize;
                            if buffer.len() < HEADER_SIZE + length {
                                break;
                            }
                            let body: Vec<u8> = buffer
                                .drain(..HEADER_SIZE + length)
                                .skip(HEADER_SIZE)
                                .collect();
                            if kind != PROTOCOL_MESSAGE_REGULAR || body.is_empty() {
                                continue;
                            }
                            if let Some(frames) = handle_rpc(&body, &state, &mut listeners).await {
                                for reply in frames {
                                    let mut frame = Vec::new();
                                    write_frame(&mut frame, PROTOCOL_MESSAGE_REGULAR, &reply);
                                    replies.push(frame);
                                }
                            }
                        }
                        for frame in replies {
                            if sink.send(Message::Binary(frame.into())).await.is_err() {
                                return;
                            }
                        }
                        if buffer.is_empty() && buffer.capacity() > 64 * 1024 {
                            buffer.shrink_to_fit();
                        }
                    }
                    Message::Close(_) => return,
                    Message::Ping(data) => {
                        if sink.send(Message::Pong(data)).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
            pushed = outbound_rx.recv() => {
                match pushed {
                    Ok(ev) => {
                        let bodies = channel_change_events(
                            "zcode-agent",
                            ev.event_name,
                            &ev.payload,
                            &listeners,
                        );
                        for body in bodies {
                            let mut frame = Vec::new();
                            write_frame(&mut frame, PROTOCOL_MESSAGE_REGULAR, &body);
                            if sink.send(Message::Binary(frame.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
            _ = groups_rx.recv() => {
                let payload=json!({"channel":"state:task-groups","data":null});
                for body in channel_change_events("broadcast","onMessage",&payload,&listeners) {
                    let mut frame=Vec::new();
                    write_frame(&mut frame,PROTOCOL_MESSAGE_REGULAR,&body);
                    if sink.send(Message::Binary(frame.into())).await.is_err(){return;}
                }
            }
            term_ev = terminal_rx.recv() => {
                match term_ev {
                    Ok(ev) => {
                        let (event_name, target_id, payload) = match ev {
                            TerminalEvent::Data { id, data } => ("onDynamicData", id, json!(data)),
                            TerminalEvent::Exit { id, code } => ("onDynamicExit", id, json!(code)),
                        };
                        let bodies = dynamic_channel_events(
                            "terminal",
                            event_name,
                            &target_id,
                            &payload,
                            &listeners,
                        );
                        for body in bodies {
                            let mut frame = Vec::new();
                            write_frame(&mut frame, PROTOCOL_MESSAGE_REGULAR, &body);
                            if sink.send(Message::Binary(frame.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

fn write_frame(out: &mut Vec<u8>, kind: u8, body: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&0u32.to_be_bytes()); // id
    out.extend_from_slice(&0u32.to_be_bytes()); // ack
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
}

fn encode_reply_ok(id: u64, data: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    serialize_into(&mut out, &json!([RESPONSE_PROMISE_SUCCESS, id]));
    serialize_into(&mut out, data);
    out
}

fn encode_reply_err(id: u64, message: &str) -> Vec<u8> {
    let mut out = Vec::new();
    serialize_into(&mut out, &json!([RESPONSE_PROMISE_ERROR, id]));
    serialize_into(
        &mut out,
        &json!({ "message": message, "name": "Error", "stack": Value::Null }),
    );
    out
}

/// Decode one ChannelServer request frame; returns response body bytes
/// (each header tuple + arg already serialized) when the client must be
/// answered. May return multiple frames (reply + change events).
async fn handle_rpc(
    body: &[u8],
    state: &WebState,
    listeners: &mut HashMap<u64, (String, String, Option<Value>)>,
) -> Option<Vec<Vec<u8>>> {
    let mut cursor = 0usize;
    let header = vql_read(body, &mut cursor)?;
    let arg = vql_read(body, &mut cursor);
    let Value::Array(fields) = header else {
        return None;
    };
    if fields.len() < 2 {
        return None;
    }
    let kind = fields.first()?.as_u64()?;
    let id = fields.get(1)?.as_u64()?;
    match kind {
        REQUEST_PROMISE if fields.len() == 4 => {
            let channel = fields[2].as_str()?;
            let method = fields[3].as_str()?;
            let arg = arg.unwrap_or(Value::Null);
            let mut out = Vec::new();
            let mut bodies: Vec<Vec<u8>> = Vec::new();
            if channel == "provider-settings" && method == "testModelConnectivity" {
                let first_arg = arg.as_array().and_then(|a| a.first());
                let checked_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let mut health_event: Option<Value> = None;
                let payload = match state.providers.connectivity_target(first_arg) {
                    Ok((profile, model_id)) => {
                        let check = state.llm.test_model_connectivity(&profile, &model_id).await;
                        let health_entry = json!({
                            "providerId": profile.id,
                            "modelId": model_id,
                            "bolt": check.bolt,
                            "ttftMs": check.ttft_ms,
                            "statusCode": check.status,
                            "retryAfterSecs": check.retry_after_secs,
                            "activeKeysCount": check.active_keys_count,
                            "totalKeysCount": check.total_keys_count,
                            "keyResults": check.key_results,
                            "error": if check.ok { Value::Null } else { json!(check.message) },
                            "checkedAt": checked_at,
                        });
                        state.providers.record_model_health(
                            &profile.id,
                            &model_id,
                            health_entry.clone(),
                        );
                        health_event = Some(health_entry);

                        if check.ok {
                            json!({
                                "success": true,
                                "latencyMs": check.latency_ms,
                                "ttftMs": check.ttft_ms,
                                "statusCode": check.status,
                                "bolt": check.bolt,
                                "activeKeysCount": check.active_keys_count,
                                "totalKeysCount": check.total_keys_count,
                                "keyResults": check.key_results,
                                "checkedAt": checked_at,
                            })
                        } else {
                            let code = check
                                .error_code
                                .unwrap_or_else(|| "connection-failed".to_owned());
                            json!({
                                "success": false,
                                "latencyMs": check.latency_ms,
                                "ttftMs": check.ttft_ms,
                                "statusCode": check.status,
                                "bolt": check.bolt,
                                "retryAfterSecs": check.retry_after_secs,
                                "activeKeysCount": check.active_keys_count,
                                "totalKeysCount": check.total_keys_count,
                                "keyResults": check.key_results,
                                "checkedAt": checked_at,
                                "error": {
                                    "code": code,
                                    "message": check.message,
                                    "statusCode": check.status,
                                    "latencyMs": check.latency_ms,
                                }
                            })
                        }
                    }
                    Err(err_json) => err_json,
                };
                bodies.push(encode_reply_ok(id, &payload));
                if let Some(ev) = health_event {
                    bodies.extend(channel_change_events(
                        "provider-settings",
                        "onDidHealthChange",
                        &ev,
                        listeners,
                    ));
                }
                return Some(bodies);
            }
            if matches!(channel, "provider-settings" | "model-selection") {
                match state.providers.dispatch(channel, method, &arg) {
                    crate::provider_store::Dispatch::Reply(data) => {
                        bodies.push(encode_reply_ok(id, &data));
                        // A provider-settings mutation rewrote both views; the UI
                        // subscribes to onDidChange to keep the chat picker live.
                        if channel == "provider-settings" && is_mutating_method(method) {
                            state.agent.sync_providers_to_runtime();
                            bodies.extend(provider_change_events(&state.providers, listeners));
                        }
                        return Some(bodies);
                    }
                    crate::provider_store::Dispatch::Fail(message) => {
                        bodies.push(encode_reply_err(id, &message));
                        return Some(bodies);
                    }
                }
            }
            if channel == "setting" {
                match state.settings.dispatch(method, &arg) {
                    Ok((data, changed)) => {
                        bodies.push(encode_reply_ok(id, &data));
                        if changed {
                            let snapshot = state.settings.get();
                            bodies.extend(channel_change_events(
                                "setting",
                                "onDidChange",
                                &snapshot,
                                listeners,
                            ));
                        }
                        return Some(bodies);
                    }
                    Err(message) => {
                        bodies.push(encode_reply_err(id, &message));
                        return Some(bodies);
                    }
                }
            }
            if channel == "project" {
                match state.projects.dispatch(method, &arg, &state.store) {
                    Ok((data, changed)) => {
                        bodies.push(encode_reply_ok(id, &data));
                        if changed {
                            let tree = serde_json::to_value(state.projects.read_tree(
                                &state.store,
                                false,
                                true,
                                None,
                            ))
                            .unwrap_or(Value::Null);
                            bodies.extend(channel_change_events(
                                "project",
                                "onDidChange",
                                &tree,
                                listeners,
                            ));
                        }
                        return Some(bodies);
                    }
                    Err(message) => {
                        bodies.push(encode_reply_err(id, &message));
                        return Some(bodies);
                    }
                }
            }
            if channel == "zcode-session" {
                let data = handle_zcode_session(method, &arg, state);
                bodies.push(encode_reply_ok(id, &data));
                return Some(bodies);
            }
            if channel == "zcode-task" {
                let data = handle_zcode_task(method, &arg, state);
                bodies.push(encode_reply_ok(id, &data));
                return Some(bodies);
            }
            if channel == "window-controller" {
                let data = handle_window_controller(method, &arg, state);
                bodies.push(encode_reply_ok(id, &data));
                return Some(bodies);
            }
            if channel == "zcode-agent" {
                match state.agent.dispatch(method, &arg) {
                    Ok((data, post_events)) => {
                        // Reply ACK (201) strictly precedes any initial snapshot EventFire (204).
                        bodies.push(encode_reply_ok(id, &data));
                        let mut index_changed = false;
                        for ev in post_events {
                            if ev.event_name == "onDynamicSessionsIndexFrame" {
                                index_changed = true;
                            }
                            bodies.extend(channel_change_events(
                                "zcode-agent",
                                ev.event_name,
                                &ev.payload,
                                listeners,
                            ));
                        }
                        if index_changed {
                            bodies.extend(channel_change_events(
                                "project",
                                "onDidChange",
                                &Value::Null,
                                listeners,
                            ));
                        }
                        return Some(bodies);
                    }
                    Err(message) => {
                        bodies.push(encode_reply_err(id, &message));
                        return Some(bodies);
                    }
                }
            }
            if channel == "git" {
                match crate::git_rpc::handle_git(method, &arg, &state.workspace).await {
                    Ok(data) => {
                        bodies.push(encode_reply_ok(id, &data));
                        return Some(bodies);
                    }
                    Err(message) => {
                        bodies.push(encode_reply_err(id, &message));
                        return Some(bodies);
                    }
                }
            }
            if channel == "subagents" {
                let data = handle_subagents(method, &arg, state);
                bodies.push(encode_reply_ok(id, &data));
                return Some(bodies);
            }
            if channel == "skills" {
                let state_dir = state
                    .runtime
                    .as_ref()
                    .map(|r| r.state_path().to_path_buf())
                    .unwrap_or_else(|| state.workspace.join(".zcode-web-state"));
                match handle_skills(method, &arg, &state.workspace, &state_dir).await {
                    Ok(data) => bodies.push(encode_reply_ok(id, &data)),
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if channel == "commands" {
                match handle_commands(method, &arg, &state.workspace).await {
                    Ok(data) => bodies.push(encode_reply_ok(id, &data)),
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if (channel == "memory"
                && (method == "loadPhaseMemory"
                    || (method == "loadMemory"
                        && arg.pointer("/0/scope").and_then(Value::as_str) == Some("phase"))))
                || (channel == "task-groups" && method == "phaseStatus")
            {
                let sid = arg
                    .pointer("/0/taskId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let data=state.projects.core_task_id_for_session(sid).filter(|tid|state.projects.session_id_for_task(*tid)==sid)
                    .and_then(|tid|state.store.lock().ok().map(|s|s.snapshot().runs.iter().filter(|r|r.task_id==tid)
                    .flat_map(|r|r.progress.phases.iter().enumerate().filter(|(_,p)|p.done).map(move |(idx,p)|json!({"runId":r.id,"index":idx,"phase":p}))).collect::<Vec<_>>()));
                bodies.push(encode_reply_ok(id, &json!(data.unwrap_or_default())));
                return Some(bodies);
            }
            if channel == "task-groups" {
                let path = state
                    .runtime
                    .as_ref()
                    .map(|r| r.state_path().to_path_buf())
                    .unwrap_or_else(|| state.workspace.join(".zcode-web-state"));
                let op = method.to_string();
                let projects = state.projects.clone();
                let store = state.store.clone();
                let result = tokio::task::spawn_blocking(move || {
                    crate::task_groups::dispatch_checked(
                        &path,
                        &op,
                        arg.as_array().map(Vec::as_slice).unwrap_or_default(),
                        || projects.list_sessions_view(&store),
                    )
                })
                .await;
                match result {
                    Ok(Ok(data)) => {
                        bodies.push(encode_reply_ok(id, &data));
                        if matches!(method, "move" | "save" | "ungroup" | "admit") {
                            let _ = state.groups_changed.send(());
                        }
                    }
                    Ok(Err(message)) => bodies.push(encode_reply_err(id, &message)),
                    Err(_) => bodies.push(encode_reply_err(id, "task-group.storage")),
                }
                return Some(bodies);
            }
            if channel == "memory"
                && method == "saveMemory"
                && arg.pointer("/0/scope").and_then(Value::as_str) == Some("phase")
            {
                // Only the runtime can commit a phase, together with the run cursor.
                bodies.push(encode_reply_err(id, "phase-memory.runtime-only"));
                return Some(bodies);
            }
            if channel == "memory" {
                match handle_memory(method, &arg, &state.workspace).await {
                    Ok(data) => bodies.push(encode_reply_ok(id, &data)),
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if channel == "hooks" {
                match handle_hooks(method, &arg, &state.workspace).await {
                    Ok(data) => bodies.push(encode_reply_ok(id, &data)),
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if channel == "usage-stats" {
                let data = handle_usage_stats(method, &arg, &state.store);
                bodies.push(encode_reply_ok(id, &data));
                return Some(bodies);
            }
            if channel == "file" {
                match crate::file_rpc::handle_file_rpc(method, &arg, &state.workspace) {
                    Ok(data) => bodies.push(encode_reply_ok(id, &data)),
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if channel == "file-watcher" {
                let data = state.file_watchers.dispatch(method);
                bodies.push(encode_reply_ok(id, &data));
                return Some(bodies);
            }
            if channel == "terminal" {
                match state
                    .terminals
                    .dispatch(method, &arg, &state.workspace)
                    .await
                {
                    Ok(data) => bodies.push(encode_reply_ok(id, &data)),
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if channel == "settings-sync" {
                match crate::settings_sync_rpc::handle_settings_sync(
                    method,
                    &arg,
                    &state.workspace,
                ) {
                    Ok(data) => bodies.push(encode_reply_ok(id, &data)),
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if channel == "oauth" {
                match state
                    .oauth
                    .dispatch(method, &arg, &state.providers)
                    .await
                {
                    Ok((data, changed)) => {
                        bodies.push(encode_reply_ok(id, &data));
                        if changed {
                            let status = state.oauth.safe_status_json();
                            bodies.extend(channel_change_events(
                                "oauth",
                                "onDidChangeSession",
                                &status,
                                listeners,
                            ));
                        }
                    }
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            if channel == "mcp-sync" {
                match crate::mcp_rpc::handle_mcp_sync(
                    method,
                    &arg,
                    &state.workspace,
                    state.runtime.as_ref(),
                )
                .await
                {
                    Ok((data, changed)) => {
                        bodies.push(encode_reply_ok(id, &data));
                        if changed {
                            bodies.extend(channel_change_events(
                                "mcp-sync",
                                "onDidChangeMcpStatus",
                                &data,
                                listeners,
                            ));
                        }
                    }
                    Err(message) => bodies.push(encode_reply_err(id, &message)),
                }
                return Some(bodies);
            }
            let (status, data) = stub_call(channel, method, arg, &state.workspace, state.version);
            match status {
                Stub::Success => {
                    serialize_into(&mut out, &json!([RESPONSE_PROMISE_SUCCESS, id]));
                    serialize_into(&mut out, &data);
                    Some(vec![out])
                }
                Stub::Error => {
                    serialize_into(&mut out, &json!([RESPONSE_PROMISE_ERROR, id]));
                    serialize_into(
                        &mut out,
                        &json!({
                            "message": format!("{channel}.{method} is not implemented by zcode-rust yet"),
                            "name": "NotImplemented",
                            "stack": Value::Null,
                        }),
                    );
                    Some(vec![out])
                }
                Stub::Ignore => None,
            }
        }
        REQUEST_EVENT_LISTEN if fields.len() == 4 => {
            let channel = fields[2].as_str().unwrap_or("?").to_owned();
            let method = fields[3].as_str().unwrap_or("?").to_owned();
            if !matches!(
                channel.as_str(),
                "broadcast"
                    | "file-watcher"
                    | "mcp-sync"
                    | "model-selection"
                    | "oauth"
                    | "project"
                    | "provider-settings"
                    | "setting"
                    | "terminal"
                    | "window-controller"
                    | "zcode-agent"
            ) {
                log_unknown(&channel, &method, arg.as_ref(), true);
            }
            let replay = if channel == "terminal" && method == "onDynamicData" {
                let target = match &arg {
                    Some(Value::String(s)) => Some(s.as_str()),
                    Some(Value::Array(arr)) => arr.first().and_then(Value::as_str),
                    _ => None,
                };
                target.and_then(|tid| state.terminals.take_buffered_output(tid))
            } else {
                None
            };
            listeners.insert(id, (channel, method, arg));
            replay.map(|data| {
                let mut out = Vec::new();
                serialize_into(&mut out, &json!([RESPONSE_EVENT_FIRE, id]));
                serialize_into(&mut out, &json!(data));
                vec![out]
            })
        }
        REQUEST_PROMISE_CANCEL | REQUEST_EVENT_DISPOSE if fields.len() == 2 => {
            listeners.remove(&id);
            None
        }
        _ => {
            // Frames from the client's own ChannelServer (reverse channels,
            // responses to host-initiated calls) are not expected here.
            if kind < RESPONSE_INITIALIZE {
                eprintln!("[rpc] unhandled request kind={kind} fields={fields:?}");
            }
            None
        }
    }
}

fn is_mutating_method(method: &str) -> bool {
    !matches!(
        method,
        "getView"
            | "refresh"
            | "resolveModelConfig"
            | "testModelConnectivity"
            | "getModelHealthSnapshot"
    )
}

/// EventFire bodies for the onDidChange subscriptions the provider/editor UI
/// holds, so a persisted mutation propagates to the chat picker immediately.
fn provider_change_events(
    providers: &Arc<ProviderStore>,
    listeners: &HashMap<u64, (String, String, Option<Value>)>,
) -> Vec<Vec<u8>> {
    let mut bodies = Vec::new();
    for (id, (channel, method, _)) in listeners {
        if method != "onDidChange" {
            continue;
        }
        if channel != "provider-settings" && channel != "model-selection" {
            continue;
        }
        let crate::provider_store::Dispatch::Reply(data) =
            providers.dispatch(channel, "getView", &json!([]))
        else {
            continue;
        };
        let mut out = Vec::new();
        serialize_into(&mut out, &json!([RESPONSE_EVENT_FIRE, *id]));
        serialize_into(&mut out, &data);
        bodies.push(out);
    }
    bodies
}

fn channel_change_events(
    channel_name: &str,
    event_name: &str,
    payload: &Value,
    listeners: &HashMap<u64, (String, String, Option<Value>)>,
) -> Vec<Vec<u8>> {
    let mut bodies = Vec::new();
    for (id, (channel, method, _)) in listeners {
        if channel == channel_name && method == event_name {
            let mut out = Vec::new();
            serialize_into(&mut out, &json!([RESPONSE_EVENT_FIRE, *id]));
            serialize_into(&mut out, payload);
            bodies.push(out);
        }
    }
    bodies
}

fn dynamic_channel_events(
    channel_name: &str,
    event_name: &str,
    target_id: &str,
    payload: &Value,
    listeners: &HashMap<u64, (String, String, Option<Value>)>,
) -> Vec<Vec<u8>> {
    let mut bodies = Vec::new();
    for (id, (channel, method, arg)) in listeners {
        if channel != channel_name || method != event_name {
            continue;
        }
        let matches_target = match arg {
            Some(Value::String(s)) => s == target_id,
            Some(Value::Array(arr)) => arr.first().and_then(Value::as_str) == Some(target_id),
            None | Some(Value::Null) => true,
            _ => false,
        };
        if matches_target {
            let mut out = Vec::new();
            serialize_into(&mut out, &json!([RESPONSE_EVENT_FIRE, *id]));
            serialize_into(&mut out, payload);
            bodies.push(out);
        }
    }
    bodies
}

fn handle_zcode_session(method: &str, arg: &Value, state: &WebState) -> Value {
    let arg0 = arg.as_array().and_then(|a| a.first()).unwrap_or(arg);
    match method {
        "list" | "listSessions" | "getAll" => state.projects.list_sessions_view(&state.store),
        "readWorkspacePresentation" => {
            let ws_path = arg0
                .get("workspacePath")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| state.workspace.to_string_lossy().into_owned());
            let slash_commands = load_slash_commands(Path::new(&ws_path));
            json!({
                "workspace": {
                    "workspacePath": ws_path,
                    "workspaceKey": ws_path,
                },
                "mode": "code",
                "slashCommands": slash_commands,
            })
        }
        _ => Value::Null,
    }
}

fn handle_zcode_task(method: &str, _arg: &Value, state: &WebState) -> Value {
    match method {
        "initialize" => json!({
            "available": true,
            "version": state.version,
        }),
        "list" | "getAll" | "listTasks" => state.projects.list_sessions_view(&state.store),
        "scanImportableClaudeSessions" => json!([]),
        "importClaudeSessions" => json!({
            "imported": [],
            "skipped": [],
            "failed": [],
        }),
        "getWorkspaceProviderConfigFile" => Value::Null,
        _ => Value::Null,
    }
}

fn handle_window_controller(method: &str, _arg: &Value, state: &WebState) -> Value {
    match method {
        "getState" | "restore" | "get" => {
            let projects = state.projects.read_projects(false, None);
            let first_project_id = projects.first().map(|p| p.id.clone());
            let ws_path = projects
                .first()
                .and_then(|p| {
                    p.roots
                        .iter()
                        .find(|r| r.is_primary)
                        .or_else(|| p.roots.first())
                })
                .map(|r| r.root_path.clone())
                .unwrap_or_else(|| state.workspace.to_string_lossy().into_owned());
            let sessions = state.projects.list_sessions_view(&state.store);
            let first_task_id = sessions
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|t| t.get("taskId"))
                .cloned()
                .unwrap_or(Value::Null);

            json!({
                "version": 1,
                "workspacePath": ws_path,
                "projectId": first_project_id,
                "taskId": first_task_id,
                "sessions": sessions,
                "tasks": sessions,
            })
        }
        "listTaskList" | "listTasks" => state.projects.list_sessions_view(&state.store),
        "subscribeControllerV4" | "subscribe" => Value::Null,
        _ => Value::Null,
    }
}

fn handle_subagents(method: &str, _arg: &Value, state: &WebState) -> Value {
    match method {
        "list" => {
            let profiles = state
                .runtime
                .as_ref()
                .map(|r| r.subagents().list_profiles())
                .unwrap_or_else(zcode_runtime::subagent_runner::builtin_profiles);
            let agents: Vec<Value> = profiles
                .into_iter()
                .map(|p| {
                    let is_readonly = p.name.eq_ignore_ascii_case("Explore");
                    json!({
                        "id": format!("built-in:{}", p.name),
                        "name": p.name,
                        "description": p.description,
                        "systemPrompt": p.system_prompt,
                        "tools": p.allowed_tools,
                        "maxTurns": p.max_steps,
                        "inheritParentModel": p.model.is_none(),
                        "path": format!("built-in://{}", p.name),
                        "scope": "built-in",
                        "source": "built-in",
                        "enabled": true,
                        "readOnly": is_readonly,
                    })
                })
                .collect();
            json!({
                "agents": agents,
                "userAgents": [],
                "pluginAgents": [],
                "capability": {
                    "supported": true,
                    "canCreate": false,
                    "canEdit": false,
                    "canDelete": false,
                },
                "diagnostics": [],
            })
        }
        _ => Value::Null,
    }
}

/// Reads markdown slash-commands from `.zcode/commands/*.md` and `~/.zcode/commands/*.md`.
fn load_slash_commands(workspace: &Path) -> Vec<Value> {
    let mut dirs = vec![workspace.join(".zcode").join("commands")];
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        dirs.push(PathBuf::from(home).join(".zcode").join("commands"));
    }
    let mut commands = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !seen.insert(stem.to_string()) {
                continue;
            }
            let first_line = std::fs::read_to_string(&path)
                .ok()
                .and_then(|body| {
                    body.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && !l.starts_with("---"))
                        .map(|l| l.trim_start_matches('#').trim().to_string())
                })
                .unwrap_or_default();
            commands.push(json!({
                "name": stem,
                "command": format!("/{stem}"),
                "description": first_line,
            }));
        }
    }
    commands.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .cmp(&b.get("name").and_then(Value::as_str))
    });
    commands
}
