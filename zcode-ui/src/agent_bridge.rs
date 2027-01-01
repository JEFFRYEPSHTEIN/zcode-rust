//! Bridges `@zcode/web` Protocol V4 (`zcode-agent` channel) to `zcode_runtime::AgentRuntime`
//! and `zcode_core::Store`.

mod attachments;
mod followups;
mod subagents;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::sync::broadcast;
use zcode_core::{
    Change, Effort, MessageRole, Mode, ProviderStore as CoreProviderStore, RunStatus, Store,
    Submission, Task,
};
use zcode_runtime::{AgentRuntime, StreamEvent};
use zcode_tools::approval::{ApprovalDecision, ApprovalMode};

use crate::{project_store::ProjectStore, provider_store::ProviderStore as WebProviderStore};

const V4_WIRE_VERSION: u64 = 3;

#[derive(Clone, Debug)]
pub struct OutboundAgentEvent {
    /// Event method on `zcode-agent`, e.g. `"onDynamicConversationFrame"`.
    pub event_name: &'static str,
    pub payload: Value,
}

#[derive(Clone, Debug)]
struct TopicSub {
    subscription_id: String,
    topic: String,
    next_ordinal: u64,
}

#[derive(Clone, Debug)]
struct PendingInteractionRecord {
    interaction_id: String,
    tool_call_id: String,
    tool_name: String,
    summary: String,
    preview_diff: Option<String>,
    anchor_row_id: u64,
    created_at: u64,
}

#[derive(Clone, Debug)]
struct ActiveTurnProjection {
    run_id: u64,
    turn_id: String,
    header_row_id: u64,
    started_at: u64,
    reasoning_row_id: Option<u64>,
    reasoning_text: String,
    assistant_row_id: Option<u64>,
    assistant_text: String,
    tool_rows: HashMap<String, (u64, String, String, u64)>, // call_id -> (row_id, tool_name, input_text, started_at)
    subagent_rows: HashMap<String, (u64, u64)>, // subagent_id -> (row_id, started_at)
}

#[derive(Clone, Debug)]
struct SessionProjection {
    session_id: String,
    task_id: Option<u64>,
    workspace_path: String,
    log_epoch: String,
    seq: u64,
    revision: u64,
    next_row_id: u64,
    title: String,
    title_source: &'static str,
    provider_id: String,
    model_id: String,
    thought: String,
    collab_mode: String,
    plan_enabled: bool,
    phase: &'static str,
    last_error: Option<Value>,
    queue: Value,
    rows: Vec<Value>,
    pending_interactions: Vec<PendingInteractionRecord>,
    active_turn: Option<ActiveTurnProjection>,
    input_tokens: u64,
    output_tokens: u64,
    created_at: u64,
    last_activity_at: u64,
}

struct BridgeInner {
    epoch_prefix: String,
    next_sub_num: u64,
    next_draft_num: u64,
    sessions: HashMap<String, SessionProjection>,
    task_to_session: HashMap<u64, String>,
    conv_subs: HashMap<String, TopicSub>,
    index_subs: HashMap<String, TopicSub>,
    ws_config_subs: HashMap<String, TopicSub>,
    command_acks: HashMap<(Option<String>, String), Value>,
}

pub struct AgentBridge {
    workspace: PathBuf,
    store: Arc<Mutex<Store>>,
    web_providers: Arc<WebProviderStore>,
    core_providers: Option<Arc<Mutex<CoreProviderStore>>>,
    projects: Arc<ProjectStore>,
    runtime: Option<AgentRuntime>,
    inner: Mutex<BridgeInner>,
    events_tx: broadcast::Sender<OutboundAgentEvent>,
    frame_seq: AtomicU64,
}

impl AgentBridge {
    pub fn new(
        workspace: PathBuf,
        store: Arc<Mutex<Store>>,
        web_providers: Arc<WebProviderStore>,
        core_providers: Option<Arc<Mutex<CoreProviderStore>>>,
        projects: Arc<ProjectStore>,
        runtime: Option<AgentRuntime>,
    ) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(1024);
        let seed = now_ms();
        let bridge = Arc::new(Self {
            workspace,
            store,
            web_providers,
            core_providers,
            projects,
            runtime: runtime.clone(),
            inner: Mutex::new(BridgeInner {
                epoch_prefix: format!("ep-{seed:x}"),
                next_sub_num: 1,
                next_draft_num: 1,
                sessions: HashMap::new(),
                task_to_session: HashMap::new(),
                conv_subs: HashMap::new(),
                index_subs: HashMap::new(),
                ws_config_subs: HashMap::new(),
                command_acks: HashMap::new(),
            }),
            events_tx,
            frame_seq: AtomicU64::new(1),
        });

        bridge.sync_providers_to_runtime();

        if let Some(rt) = runtime {
            let mut rx = rt.subscribe();
            let weak = Arc::downgrade(&bridge);
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let Some(b) = weak.upgrade() else { break };
                            b.on_runtime_event(ev);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        bridge
    }

    pub fn subscribe_outbound(&self) -> broadcast::Receiver<OutboundAgentEvent> {
        self.events_tx.subscribe()
    }

    pub fn sync_providers_to_runtime(&self) {
        if let Some(core_prov) = &self.core_providers {
            if let Some(runtime) = &self.runtime {
                runtime.set_context_windows(self.web_providers.context_windows());
            }
            let exported = self.web_providers.export_core_profiles();
            if let Ok(mut guard) = core_prov.lock() {
                guard.sync_in_memory(exported);
            }
        }
    }

    fn default_model_tuple(&self) -> (String, String, String) {
        let profiles = self.web_providers.export_core_profiles();
        if let Some(p) = profiles.first() {
            let m = p.models.first().cloned().unwrap_or_default();
            return (p.id.clone(), m, "medium".to_string());
        }
        (String::new(), String::new(), "medium".to_string())
    }

    fn next_frame_id(&self) -> String {
        let n = self.frame_seq.fetch_add(1, Ordering::Relaxed);
        format!("lf-{n}")
    }

    fn emit_outbound(&self, event_name: &'static str, payload: Value) {
        let _ = self.events_tx.send(OutboundAgentEvent {
            event_name,
            payload,
        });
    }

    /// Dispatches an RPC call on channel `"zcode-agent"`.
    /// Returns `(reply_json, post_reply_events)` so `web.rs` flushes the RPC
    /// ACK frame **before** any initial snapshot `EventFire` frames.
    pub fn dispatch(
        &self,
        method: &str,
        arg: &Value,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        let arg0 = first_arg(arg);
        let ws_default = self.workspace.to_string_lossy().into_owned();

        match method {
            "helloConversationV4" => {
                let now = now_ms();
                Ok((
                    json!({
                        "kind": "hello",
                        "protocolVersion": V4_WIRE_VERSION,
                        "connectionId": "conn-zcode-rust-1",
                        "clientMode": "desktop-continuous",
                        "deliveryProfile": "continuous",
                        "serverTime": now,
                        "capabilities": {
                            "nativeDialogs": false,
                            "localTerminal": true,
                            "binaryFrames": true,
                            "compression": "none",
                            "independentPlanState": true,
                            "genUiContext": true,
                            "historyFirst": true,
                            "residentRowsRange": true
                        },
                        "auth": {}
                    }),
                    Vec::new(),
                ))
            }
            "initializeConversationV4"
            | "setConnectionFlowStateV4"
            | "prepareStorage"
            | "syncAppRuntimePreferences"
            | "syncDynamicWorkflowUserMode"
            | "ensureSessionReady"
            | "disposeWorkspace" => Ok((Value::Null, Vec::new())),

            "getStorageStartupState" => Ok((
                json!({
                    "generation": 1,
                    "state": Value::Null
                }),
                Vec::new(),
            )),

            "initialize" => {
                let ws_key = extract_workspace_key(arg0, &ws_default);
                Ok((
                    json!({
                        "available": true,
                        "workspaceKey": ws_key,
                        "protocolName": "zcode-v4",
                        "protocolVersion": V4_WIRE_VERSION,
                        "transportKind": "websocket"
                    }),
                    Vec::new(),
                ))
            }

            "getWorkspaceRuntimeIdentity" => {
                let ws_key = extract_workspace_key(arg0, &ws_default);
                Ok((
                    json!({
                        "generation": 1,
                        "identity": "zcode-rust-runtime",
                        "processId": std::process::id(),
                        "workspaceKey": ws_key
                    }),
                    Vec::new(),
                ))
            }

            "supportsWorktreeCwd"
            | "supportsExtensionInputSource"
            | "supportsConversationQuoteComment"
            | "hasActiveCuaOperationTurn" => Ok((Value::Bool(false), Vec::new())),

            "subscribeConversationV4" => self.handle_subscribe_conversation(arg0, &ws_default),
            "resyncConversationV4" => self.handle_resync_conversation(arg0),
            "unsubscribeConversationV4" => {
                if let Some(sub_id) = arg0.get("subscriptionId").and_then(Value::as_str)
                    && let Ok(mut guard) = self.inner.lock()
                {
                    guard.conv_subs.remove(sub_id);
                }
                Ok((Value::Null, Vec::new()))
            }

            "subscribeSessionsIndexV4" => self.handle_subscribe_sessions_index(arg0, &ws_default),
            "resyncSessionsIndexV4" => self.handle_resync_sessions_index(arg0, &ws_default),
            "unsubscribeSessionsIndexV4" => {
                if let Some(sub_id) = arg0.get("subscriptionId").and_then(Value::as_str)
                    && let Ok(mut guard) = self.inner.lock()
                {
                    guard.index_subs.remove(sub_id);
                }
                Ok((Value::Null, Vec::new()))
            }

            "subscribeWorkspaceConfigV4" => {
                self.handle_subscribe_workspace_config(arg0, &ws_default)
            }
            "resyncWorkspaceConfigV4" => self.handle_resync_workspace_config(arg0, &ws_default),
            "unsubscribeWorkspaceConfigV4" => {
                if let Some(sub_id) = arg0.get("subscriptionId").and_then(Value::as_str)
                    && let Ok(mut guard) = self.inner.lock()
                {
                    guard.ws_config_subs.remove(sub_id);
                }
                Ok((Value::Null, Vec::new()))
            }

            "reconcileSessionsIndexV4" => Ok((self.handle_reconcile_sessions(arg0), Vec::new())),
            "sendConversationCommandV4" => self.handle_command_v4(arg0, &ws_default),
            "queryConversationCommandsV4" => Ok((self.handle_query_commands(arg0), Vec::new())),
            "conversationRowsRangeV4" => Ok((self.handle_rows_range(arg0), Vec::new())),

            "conversationPlansV4" => {
                let sid = arg0.get("sessionId").and_then(Value::as_str).unwrap_or("1");
                let (seq, epoch) = self.session_watermark(sid);
                Ok((
                    json!({
                        "plans": [],
                        "atSeq": seq,
                        "atLogEpoch": epoch
                    }),
                    Vec::new(),
                ))
            }

            "conversationWorkflowRunsV4" => Ok((json!({ "runs": [] }), Vec::new())),
            "conversationWorkflowRunEventsV4" => {
                Ok((json!({ "events": [], "hasMore": false }), Vec::new()))
            }
            "conversationWorkflowRunArtifactsV4" => Ok((json!({ "artifacts": [] }), Vec::new())),
            "conversationFileChangesV4" => Ok((
                json!({
                    "files": 0,
                    "additions": 0,
                    "deletions": 0,
                    "state": "active",
                    "items": []
                }),
                Vec::new(),
            )),
            "conversationFileRewindPreviewV4" => Ok((
                json!({
                    "canApply": false,
                    "ignoredFiles": [],
                    "safeFiles": [],
                    "unsafeFiles": []
                }),
                Vec::new(),
            )),
            "conversationInputPredictionV4" => {
                Ok((json!({ "prediction": Value::Null }), Vec::new()))
            }
            "getContextComposition" => Ok((Value::Null, Vec::new())),
            "getSessionLifecycle" => {
                let sid = arg0.get("sessionId").and_then(Value::as_str).unwrap_or("");
                Ok((
                    json!({
                        "sessionId": sid,
                        "state": "ready"
                    }),
                    Vec::new(),
                ))
            }
            "stopSessionRuntime" => {
                if let Some(sid) = arg0.get("sessionId").and_then(Value::as_str) {
                    self.stop_session_by_id(sid);
                }
                Ok((Value::Null, Vec::new()))
            }
            "listSessions" => Ok((self.projects.list_sessions_view(&self.store), Vec::new())),
            "listSessionSubagents" => {
                let sid = arg0.get("sessionId").and_then(Value::as_str).unwrap_or("");
                let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                Ok((subagents::list_session_subagents_response(guard.sessions.get(sid)), Vec::new()))
            }
            "listMcpServerStatuses" => Ok((json!({ "servers": [] }), Vec::new())),
            "listPlugins" => Ok((json!({ "plugins": [], "diagnostics": [] }), Vec::new())),
            "getPluginReferenceCatalog" => Ok((json!({ "items": [] }), Vec::new())),
            "getSkillReferenceCatalog" => Ok((json!({ "items": [] }), Vec::new())),
            "listPluginUiSurfaces" => Ok((json!({ "surfaces": [] }), Vec::new())),
            "listSavedWorkflows" => Ok((json!({ "workflows": [] }), Vec::new())),
            "listAutomations" | "listAllAutomations" => Ok((json!([]), Vec::new())),
            "getTaskTokenUsage" => {
                let sid = arg0.get("sessionId").and_then(Value::as_str).unwrap_or("1");
                Ok((self.session_token_usage(sid), Vec::new()))
            }
            "readWorkspacePresentation" => {
                let ws_path = extract_workspace_key(arg0, &ws_default);
                Ok((
                    json!({
                        "workspace": {
                            "workspacePath": ws_path,
                            "workspaceKey": ws_path,
                        },
                        "mode": "code",
                        "slashCommands": load_v4_slash_commands(Path::new(&ws_path))
                    }),
                    Vec::new(),
                ))
            }
            _ => Ok((Value::Null, Vec::new())),
        }
    }

    // -----------------------------------------------------------------------
    // Subscriptions (Conversation, SessionsIndex, WorkspaceConfig)
    // -----------------------------------------------------------------------

    fn handle_subscribe_conversation(
        &self,
        arg0: &Value,
        ws_default: &str,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        let session_id = arg0
            .get("sessionId")
            .and_then(Value::as_str)
            .or_else(|| {
                arg0.get("topic")
                    .and_then(Value::as_str)
                    .and_then(|t| t.strip_prefix("conversation/"))
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "subscribeConversationV4 missing sessionId".to_string())?
            .to_string();
        let ws_path = extract_workspace_key(arg0, ws_default);
        let default_tuple = self.default_model_tuple();

        let (sub_id, log_epoch, wire_frame) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.ensure_session_loaded_locked(&mut guard, &session_id, &ws_path, &default_tuple);

            let sub_id = format!("sub-conv-{}", guard.next_sub_num);
            guard.next_sub_num += 1;
            let topic = format!("conversation/{session_id}");

            let Some(proj) = guard.sessions.get(&session_id) else {
                return Err(format!("session not found: {session_id}"));
            };
            let log_epoch = proj.log_epoch.clone();
            let seq = proj.seq;
            let snap = build_snapshot_json(proj);

            let logical_frame = json!({
                "topic": topic,
                "subscriptionId": sub_id,
                "fromSeq": 0,
                "toSeq": seq,
                "sentAt": now_ms(),
                "payload": {
                    "kind": "snapshot",
                    "snapshot": snap
                }
            });
            let wire = wrap_wire_complete(
                "initial",
                self.next_frame_id(),
                1,
                &topic,
                &sub_id,
                logical_frame,
            );
            guard.conv_subs.insert(
                sub_id.clone(),
                TopicSub {
                    subscription_id: sub_id.clone(),
                    topic,
                    next_ordinal: 2,
                },
            );
            (sub_id, log_epoch, wire)
        };

        let ack = json!({
            "ack": {
                "subscriptionId": sub_id,
                "mode": "snapshot",
                "logEpoch": log_epoch
            }
        });
        let post = vec![OutboundAgentEvent {
            event_name: "onDynamicConversationFrame",
            payload: wire_frame,
        }];
        Ok((ack, post))
    }

    fn handle_resync_conversation(
        &self,
        arg0: &Value,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        let sub_id = arg0
            .get("subscriptionId")
            .and_then(Value::as_str)
            .ok_or_else(|| "resyncConversationV4 missing subscriptionId".to_string())?;
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(sub_clone) = guard.conv_subs.get(sub_id).cloned() else {
            return Err("fault.subscription.notOwned".to_string());
        };
        let session_id = sub_clone
            .topic
            .strip_prefix("conversation/")
            .unwrap_or("")
            .to_string();
        let Some(proj) = guard.sessions.get(&session_id) else {
            return Err("fault.session.notFound".to_string());
        };
        let log_epoch = proj.log_epoch.clone();
        let seq = proj.seq;
        let snap = build_snapshot_json(proj);
        let ordinal = sub_clone.next_ordinal;
        if let Some(s) = guard.conv_subs.get_mut(sub_id) {
            s.next_ordinal += 1;
        }
        let logical_frame = json!({
            "topic": sub_clone.topic,
            "subscriptionId": sub_id,
            "fromSeq": 0,
            "toSeq": seq,
            "sentAt": now_ms(),
            "payload": {
                "kind": "snapshot",
                "snapshot": snap
            }
        });
        let wire = wrap_wire_complete(
            "recovery",
            self.next_frame_id(),
            ordinal,
            &sub_clone.topic,
            sub_id,
            logical_frame,
        );
        Ok((
            json!({
                "ack": {
                    "subscriptionId": sub_id,
                    "mode": "snapshot",
                    "logEpoch": log_epoch
                }
            }),
            vec![OutboundAgentEvent {
                event_name: "onDynamicConversationFrame",
                payload: wire,
            }],
        ))
    }

    fn handle_subscribe_sessions_index(
        &self,
        arg0: &Value,
        ws_default: &str,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        let ws_key = extract_workspace_key(arg0, ws_default);
        let default_tuple = self.default_model_tuple();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.hydrate_all_store_tasks_locked(&mut guard, &ws_key, &default_tuple);

        let sub_id = format!("sub-idx-{}", guard.next_sub_num);
        guard.next_sub_num += 1;
        let topic = format!("sessions-index/{ws_key}");
        let log_epoch = format!("{}-idx", guard.epoch_prefix);
        let summaries: Vec<Value> = guard
            .sessions
            .values()
            .map(|p| build_session_summary_json(p, &ws_key))
            .collect();

        let logical_frame = json!({
            "topic": topic,
            "subscriptionId": sub_id,
            "fromSeq": 0,
            "toSeq": 1,
            "sentAt": now_ms(),
            "payload": {
                "kind": "snapshot",
                "snapshot": {
                    "protocolVersion": 1,
                    "workspaceId": ws_key,
                    "logEpoch": log_epoch,
                    "sessions": summaries
                }
            }
        });
        let wire = wrap_wire_complete(
            "initial",
            self.next_frame_id(),
            1,
            &topic,
            &sub_id,
            logical_frame,
        );
        guard.index_subs.insert(
            sub_id.clone(),
            TopicSub {
                subscription_id: sub_id.clone(),
                topic,
                next_ordinal: 2,
            },
        );
        Ok((
            json!({
                "ack": {
                    "subscriptionId": sub_id,
                    "mode": "snapshot",
                    "logEpoch": log_epoch
                }
            }),
            vec![OutboundAgentEvent {
                event_name: "onDynamicSessionsIndexFrame",
                payload: wire,
            }],
        ))
    }

    fn handle_resync_sessions_index(
        &self,
        arg0: &Value,
        ws_default: &str,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        self.handle_subscribe_sessions_index(arg0, ws_default)
    }

    fn handle_subscribe_workspace_config(
        &self,
        arg0: &Value,
        ws_default: &str,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        let ws_key = extract_workspace_key(arg0, ws_default);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sub_id = format!("sub-wscfg-{}", guard.next_sub_num);
        guard.next_sub_num += 1;
        let topic = format!("workspace-config/{ws_key}");
        let log_epoch = format!("{}-cfg", guard.epoch_prefix);
        let slash_commands = load_v4_slash_commands(Path::new(&ws_key));

        let logical_frame = json!({
            "topic": topic,
            "subscriptionId": sub_id,
            "fromSeq": 0,
            "toSeq": 1,
            "sentAt": now_ms(),
            "payload": {
                "kind": "snapshot",
                "snapshot": {
                    "protocolVersion": 1,
                    "workspaceId": ws_key,
                    "logEpoch": log_epoch,
                    "config": {
                        "configOptions": [],
                        "slashCommands": slash_commands
                    }
                }
            }
        });
        let wire = wrap_wire_complete(
            "initial",
            self.next_frame_id(),
            1,
            &topic,
            &sub_id,
            logical_frame,
        );
        guard.ws_config_subs.insert(
            sub_id.clone(),
            TopicSub {
                subscription_id: sub_id.clone(),
                topic,
                next_ordinal: 2,
            },
        );
        Ok((
            json!({
                "ack": {
                    "subscriptionId": sub_id,
                    "mode": "snapshot",
                    "logEpoch": log_epoch
                }
            }),
            vec![OutboundAgentEvent {
                event_name: "onDynamicWorkspaceConfigFrame",
                payload: wire,
            }],
        ))
    }

    fn handle_resync_workspace_config(
        &self,
        arg0: &Value,
        ws_default: &str,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        self.handle_subscribe_workspace_config(arg0, ws_default)
    }

    fn handle_reconcile_sessions(&self, arg0: &Value) -> Value {
        let ids: Vec<String> = arg0
            .get("sessionIds")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let default_tuple = self.default_model_tuple();
        let ws_default = self.workspace.to_string_lossy().into_owned();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.hydrate_all_store_tasks_locked(&mut guard, &ws_default, &default_tuple);

        let out: Vec<Value> = ids
            .into_iter()
            .map(|sid| match guard.sessions.get(&sid) {
                Some(p) => json!({
                    "sessionId": sid,
                    "exists": true,
                    "deleted": false,
                    "title": p.title,
                    "titleSource": p.title_source,
                    "createdAt": p.created_at,
                    "updatedAt": p.last_activity_at,
                    "lastOutcome": phase_to_outcome(p.phase)
                }),
                None => json!({
                    "sessionId": sid,
                    "exists": false,
                    "deleted": false
                }),
            })
            .collect();
        json!({ "sessions": out })
    }

    // -----------------------------------------------------------------------
    // V4 Commands (`createSession`, `sendText`, `stop`, `resolveInteraction`, ...)
    // -----------------------------------------------------------------------

    fn handle_command_v4(
        &self,
        arg0: &Value,
        ws_default: &str,
    ) -> Result<(Value, Vec<OutboundAgentEvent>), String> {
        let ws_path = extract_workspace_key(arg0, ws_default);
        let project_id_opt = arg0
            .get("projectId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let envelope = arg0
            .get("envelope")
            .or_else(|| arg0.get("command"))
            .unwrap_or(arg0);

        let command_id = envelope
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("cmd-0")
            .to_string();
        let client_id = envelope
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("web-client")
            .to_string();
        let session_id_opt = envelope
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let cmd_type = envelope
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let payload = envelope.get("payload").unwrap_or(&Value::Null);

        self.sync_providers_to_runtime();
        let default_tuple = self.default_model_tuple();

        if matches!(cmd_type,"sendText"|"sendGoalCommand"|"deleteQueueItem"|"reorderQueueItem"|"lockQueueItemEdit"|"editQueueItem"|"releaseQueueItemEdit"|"setAutoDrain")
            && let Some(sid)=session_id_opt.as_deref()
            && let Some(result)=self.handle_followup(sid,&command_id,&client_id,cmd_type,payload,&ws_path,&default_tuple)? {
                return Ok(result);
        }
        match cmd_type {
            "createSession" => {
                let requested_sid = payload
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let first_input = payload.get("firstInput");

                if let Some(fi) = first_input
                    && let Some(text) = fi.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    let (prov_id, model_id, thought, effort) =
                        extract_selection(fi.get("modelSelection"), &default_tuple);
                    let (collab_mode, plan_enabled, core_mode) = extract_mode(fi);
                    self.apply_approval_mode(core_mode);

                    let task_id = self.submit_to_core_store(
                        0,
                        text,
                        &ws_path,
                        &prov_id,
                        &model_id,
                        effort,
                        core_mode,
                    )?;
                    let sid = requested_sid.unwrap_or_else(|| task_id.to_string());
                    self.projects.bind_session_id(task_id, &sid);
                    if let Some(pid) = project_id_opt {
                        let _ = self.projects.move_task(&sid, Some(pid));
                    }

                    let mut post_events = Vec::new();
                    let rev = {
                        let mut guard = self
                            .inner
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut proj = new_empty_projection(
                            sid.clone(),
                            Some(task_id),
                            ws_path.clone(),
                            &guard.epoch_prefix,
                            (prov_id, model_id, thought),
                        );
                        proj.collab_mode = collab_mode;
                        proj.plan_enabled = plan_enabled;
                        proj.title = summarize_title(text);
                        proj.title_source = "generated";
                        begin_user_turn_on_projection(&mut proj, text, &command_id, &client_id);
                        let rev = proj.revision;
                        let summary = build_session_summary_json(&proj, &ws_path);
                        guard.task_to_session.insert(task_id, sid.clone());
                        guard.sessions.insert(sid.clone(), proj);
                        post_events.extend(self.collect_index_upsert_frames_locked(
                            &mut guard,
                            &ws_path,
                            summary,
                        ));
                        rev
                    };

                    if let Some(rt) = &self.runtime {
                        rt.wake_worker();
                    }

                    let ack = json!({
                        "commandId": command_id,
                        "status": "accepted",
                        "revisionAtDecision": rev,
                        "result": {
                            "type": "createSession",
                            "sessionId": sid,
                            "input": {
                                "delivery": "startNow",
                                "inputId": format!("in-{command_id}")
                            }
                        }
                    });
                    self.record_ack(None, &command_id, &ack);
                    return Ok((ack, post_events));
                }

                // Draft empty session (no firstInput yet)
                let mut post_events = Vec::new();
                let (sid, rev) = {
                    let mut guard = self
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let sid = requested_sid.unwrap_or_else(|| {
                        let n = guard.next_draft_num;
                        guard.next_draft_num += 1;
                        format!("s-{:x}-{n}", now_ms())
                    });
                    let proj = new_empty_projection(
                        sid.clone(),
                        None,
                        ws_path.clone(),
                        &guard.epoch_prefix,
                        default_tuple,
                    );
                    let rev = proj.revision;
                    let summary = build_session_summary_json(&proj, &ws_path);
                    guard.sessions.insert(sid.clone(), proj);
                    post_events.extend(self.collect_index_upsert_frames_locked(
                        &mut guard,
                        &ws_path,
                        summary,
                    ));
                    (sid, rev)
                };

                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": rev,
                    "result": {
                        "type": "createSession",
                        "sessionId": sid
                    }
                });
                self.record_ack(None, &command_id, &ack);
                Ok((ack, post_events))
            }

            "sendText" | "sendGoalCommand" => {
                let sid = session_id_opt
                    .clone()
                    .ok_or_else(|| "sendText requires envelope.sessionId".to_string())?;
                let raw_text = payload
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let (merged_text, _img_parts) =
                    attachments::format_attachments_for_prompt(raw_text, payload.get("attachments"));
                let text = merged_text.trim();
                if text.is_empty() {
                    return Ok((
                        json!({
                            "commandId": command_id,
                            "status": "rejected",
                            "reasonCode": "guard.emptyInput",
                            "message": "Message text cannot be empty",
                            "revisionAtDecision": 0
                        }),
                        Vec::new(),
                    ));
                }

                let (existing_task_id, session_fallback) = {
                    let mut guard = self
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    self.ensure_session_loaded_locked(&mut guard, &sid, &ws_path, &default_tuple);
                    let proj = guard.sessions.get(&sid);
                    let tid = proj.and_then(|p| p.task_id);
                    let fallback = proj
                        .map(|p| {
                            (
                                if p.provider_id.is_empty() {
                                    default_tuple.0.clone()
                                } else {
                                    p.provider_id.clone()
                                },
                                if p.model_id.is_empty() {
                                    default_tuple.1.clone()
                                } else {
                                    p.model_id.clone()
                                },
                                if p.thought.is_empty() {
                                    default_tuple.2.clone()
                                } else {
                                    p.thought.clone()
                                },
                            )
                        })
                        .unwrap_or_else(|| default_tuple.clone());
                    (tid, fallback)
                };

                let (prov_id, model_id, thought, effort) =
                    extract_selection(payload.get("modelSelection"), &session_fallback);
                let (collab_mode, plan_enabled, core_mode) = extract_mode(payload);
                self.apply_approval_mode(core_mode);

                let target_id = existing_task_id.unwrap_or(0);
                let task_id = self.submit_to_core_store(
                    target_id,
                    text,
                    &ws_path,
                    &prov_id,
                    &model_id,
                    effort,
                    core_mode,
                )?;
                self.projects.bind_session_id(task_id, &sid);
                if let Some(pid) = project_id_opt {
                    let _ = self.projects.move_task(&sid, Some(pid));
                }

                let mut post_events = Vec::new();
                let rev = {
                    let mut guard = self
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.task_to_session.insert(task_id, sid.clone());
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return Err("session disappeared".to_string());
                    };
                    proj.task_id = Some(task_id);
                    if !prov_id.is_empty() {
                        proj.provider_id = prov_id;
                    }
                    if !model_id.is_empty() {
                        proj.model_id = model_id;
                    }
                    proj.thought = thought;
                    proj.collab_mode = collab_mode;
                    proj.plan_enabled = plan_enabled;
                    if proj.title.is_empty() || proj.title_source == "default" {
                        proj.title = summarize_title(text);
                        proj.title_source = "generated";
                    }

                    let from_seq = proj.seq;
                    let deltas =
                        begin_user_turn_on_projection(proj, text, &command_id, &client_id);
                    let rev = proj.revision;
                    let to_seq = proj.seq;
                    let summary = build_session_summary_json(proj, &ws_path);

                    post_events.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        deltas,
                    ));
                    post_events.extend(self.collect_index_upsert_frames_locked(
                        &mut guard,
                        &ws_path,
                        summary,
                    ));
                    rev
                };

                if let Some(rt) = &self.runtime {
                    rt.wake_worker();
                }

                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": rev,
                    "result": {
                        "type": "inputAccepted",
                        "delivery": "startNow",
                        "inputId": format!("in-{command_id}")
                    }
                });
                self.record_ack(Some(sid), &command_id, &ack);
                Ok((ack, post_events))
            }

            "stop" => {
                let sid = session_id_opt.clone().unwrap_or_default();
                let rev = self.stop_session_by_id(&sid);
                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": rev
                });
                self.record_ack(session_id_opt, &command_id, &ack);
                Ok((ack, Vec::new()))
            }

            "resolveInteraction" => {
                let interaction_id = payload
                    .get("interactionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let answer = payload.get("answer").unwrap_or(&Value::Null);
                let option_id = answer.get("optionId").and_then(Value::as_str);
                let action = answer.get("action").and_then(Value::as_str);
                let free_text = answer
                    .get("freeText")
                    .and_then(Value::as_str)
                    .map(str::to_string);

                let decision = match (option_id, action) {
                    (Some("allowAlways" | "allowAndSwitchGuarded" | "fullAccess"), _) => {
                        ApprovalDecision::AllowSessionForTool(String::new())
                    }
                    (Some("allowOnce" | "allow"), _) | (_, Some("accept")) => {
                        ApprovalDecision::AllowOnce
                    }
                    _ => ApprovalDecision::Deny(free_text),
                };

                if let Some(rt) = &self.runtime {
                    rt.approval().resolve(interaction_id, decision);
                }

                let rev = session_id_opt
                    .as_deref()
                    .map(|s| self.session_revision(s))
                    .unwrap_or(1);
                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": rev,
                    "result": {
                        "type": "resolveInteraction",
                        "resolvedBy": {
                            "clientId": client_id,
                            "optionId": option_id
                        }
                    }
                });
                self.record_ack(session_id_opt, &command_id, &ack);
                Ok((ack, Vec::new()))
            }

            "switchModelConfig" => {
                let sid = session_id_opt.clone().unwrap_or_default();
                let mut post_events = Vec::new();
                let rev = {
                    let mut guard = self
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(proj) = guard.sessions.get_mut(&sid) {
                        let sel = payload.get("modelSelection").unwrap_or(payload);
                        if let Some(p) = sel
                            .get("providerId")
                            .or_else(|| sel.get("provider"))
                            .and_then(Value::as_str)
                        {
                            proj.provider_id = p.to_string();
                        }
                        if let Some(m) = sel
                            .get("modelId")
                            .or_else(|| sel.get("model"))
                            .and_then(Value::as_str)
                        {
                            proj.model_id = m.to_string();
                        }
                        if let Some(t) = sel
                            .get("options")
                            .and_then(|o| o.get("reasoningLevel"))
                            .or_else(|| sel.get("thought"))
                            .or_else(|| sel.get("thoughtLevel"))
                            .and_then(Value::as_str)
                        {
                            proj.thought = t.to_string();
                        }
                        proj.revision += 1;
                        let from_seq = proj.seq;
                        proj.seq += 1;
                        let to_seq = proj.seq;
                        let rev = proj.revision;
                        let cfg = build_config_json(proj);
                        post_events.extend(self.collect_conv_delta_frames_locked(
                            &mut guard,
                            &sid,
                            from_seq,
                            to_seq,
                            vec![json!({
                                "op": "state.updated",
                                "patch": {
                                    "revision": rev,
                                    "config": cfg
                                }
                            })],
                        ));
                        rev
                    } else {
                        1
                    }
                };
                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": rev
                });
                self.record_ack(session_id_opt, &command_id, &ack);
                Ok((ack, post_events))
            }

            "switchCollaborationMode" => {
                let sid = session_id_opt.clone().unwrap_or_default();
                let new_mode = payload
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("build")
                    .to_string();
                let core_mode = collab_str_to_core_mode(&new_mode);
                self.apply_approval_mode(core_mode);
                let mut post_events = Vec::new();
                let rev = {
                    let mut guard = self
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(proj) = guard.sessions.get_mut(&sid) {
                        proj.plan_enabled = new_mode == "plan";
                        proj.collab_mode = new_mode;
                        proj.revision += 1;
                        let from_seq = proj.seq;
                        proj.seq += 1;
                        let to_seq = proj.seq;
                        let rev = proj.revision;
                        let cfg = build_config_json(proj);
                        post_events.extend(self.collect_conv_delta_frames_locked(
                            &mut guard,
                            &sid,
                            from_seq,
                            to_seq,
                            vec![json!({
                                "op": "state.updated",
                                "patch": {
                                    "revision": rev,
                                    "config": cfg
                                }
                            })],
                        ));
                        rev
                    } else {
                        1
                    }
                };
                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": rev
                });
                self.record_ack(session_id_opt, &command_id, &ack);
                Ok((ack, post_events))
            }

            "renameSession" => {
                let sid = session_id_opt.clone().unwrap_or_default();
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut post_events = Vec::new();
                let rev = {
                    let mut guard = self
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(proj) = guard.sessions.get_mut(&sid) {
                        if let Some(tid) = proj.task_id
                            && let Ok(mut sg) = self.store.lock()
                        {
                            let _ = sg.update(|w| {
                                w.change(Change {
                                    id: tid,
                                    action: "rename".into(),
                                    title: title.clone(),
                                })
                            });
                        }
                        proj.title = title.clone();
                        proj.title_source = "custom";
                        proj.revision += 1;
                        let from_seq = proj.seq;
                        proj.seq += 1;
                        let to_seq = proj.seq;
                        let rev = proj.revision;
                        let summary = build_session_summary_json(proj, &ws_path);
                        post_events.extend(self.collect_conv_delta_frames_locked(
                            &mut guard,
                            &sid,
                            from_seq,
                            to_seq,
                            vec![json!({
                                "op": "state.updated",
                                "patch": {
                                    "revision": rev,
                                    "meta": {
                                        "title": title,
                                        "titleSource": "custom"
                                    }
                                }
                            })],
                        ));
                        post_events.extend(self.collect_index_upsert_frames_locked(
                            &mut guard,
                            &ws_path,
                            summary,
                        ));
                        rev
                    } else {
                        1
                    }
                };
                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": rev
                });
                self.record_ack(session_id_opt, &command_id, &ack);
                Ok((ack, post_events))
            }

            "deleteSession" => {
                let sid = session_id_opt.clone().unwrap_or_default();
                let mut post_events = Vec::new();
                {
                    let mut guard = self
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(proj) = guard.sessions.remove(&sid)
                        && let Some(tid) = proj.task_id
                    {
                        guard.task_to_session.remove(&tid);
                        if let Ok(mut sg) = self.store.lock() {
                            let _ = sg.update(|w| {
                                w.change(Change {
                                    id: tid,
                                    action: "archive".into(),
                                    title: String::new(),
                                })
                            });
                        }
                    }
                    post_events.extend(self.collect_index_remove_frames_locked(
                        &mut guard,
                        &ws_path,
                        &sid,
                    ));
                }
                let ack = json!({
                    "commandId": command_id,
                    "status": "accepted",
                    "revisionAtDecision": 1
                });
                self.record_ack(session_id_opt, &command_id, &ack);
                Ok((ack, post_events))
            }

            _ => {
                let rev = session_id_opt
                    .as_deref()
                    .map(|s| self.session_revision(s))
                    .unwrap_or(1);
                let ack = json!({
                    "commandId": command_id,
                    "status": "noop",
                    "reasonCode": "proto.commandNoop",
                    "revisionAtDecision": rev
                });
                Ok((ack, Vec::new()))
            }
        }
    }

    fn handle_query_commands(&self, arg0: &Value) -> Value {
        let now = now_ms();
        let want_clock = arg0.get("clock").and_then(Value::as_bool).unwrap_or(false);
        let cmds = arg0
            .get("commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let results: Vec<Value> = cmds
            .into_iter()
            .map(|k| {
                let sid = k
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let cid = k
                    .get("commandId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let res = guard
                    .command_acks
                    .get(&(sid.clone(), cid.clone()))
                    .cloned()
                    .unwrap_or_else(|| Value::String("unknown".to_string()));
                json!({
                    "key": {
                        "sessionId": sid,
                        "commandId": cid
                    },
                    "result": res
                })
            })
            .collect();

        if want_clock {
            json!({
                "results": results,
                "clock": {
                    "serverReceiveAt": now,
                    "serverSendAt": now
                }
            })
        } else {
            json!({ "results": results })
        }
    }

    fn handle_rows_range(&self, arg0: &Value) -> Value {
        let sid = arg0.get("sessionId").and_then(Value::as_str).unwrap_or("1");
        let before = arg0.get("beforeRowId").and_then(Value::as_u64);
        let limit = arg0
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, 200) as usize;
        let default_tuple = self.default_model_tuple();
        let ws_default = self.workspace.to_string_lossy().into_owned();

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure_session_loaded_locked(&mut guard, sid, &ws_default, &default_tuple);

        let Some(proj) = guard.sessions.get(sid) else {
            return json!({
                "rows": [],
                "atSeq": 0,
                "atRevision": 0,
                "atLogEpoch": "ep-0",
                "hasMore": false
            });
        };

        let filtered: Vec<&Value> = proj
            .rows
            .iter()
            .filter(|r| match (before, r.get("rowId").and_then(Value::as_u64)) {
                (Some(b), Some(rid)) => rid < b,
                _ => true,
            })
            .collect();
        let total = filtered.len();
        let start = total.saturating_sub(limit);
        let page: Vec<Value> = filtered[start..].iter().map(|v| (*v).clone()).collect();
        json!({
            "rows": page,
            "atSeq": proj.seq,
            "atRevision": proj.revision,
            "atLogEpoch": proj.log_epoch,
            "hasMore": start > 0
        })
    }

    // -----------------------------------------------------------------------
    // Runtime StreamEvent -> Live V4 Deltas
    // -----------------------------------------------------------------------

    pub fn on_runtime_event(&self, ev: StreamEvent) {
        let mut outbound = Vec::new();
        let ws_default = self.workspace.to_string_lossy().into_owned();
        let default_tuple = self.default_model_tuple();

        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            match ev {
                StreamEvent::RunStatus {
                    run_id,
                    task_id,
                    status,
                    detail,
                } => {
                    if task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let now = now_ms();
                    proj.last_activity_at = now;
                    let from_seq = proj.seq;
                    let mut deltas = Vec::new();

                    let snap=self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).snapshot();
                    if status==RunStatus::Running && proj.active_turn.is_none()
                        && let Some(run)=snap.run(run_id)
                        && let Some(cmd)=run.progress.source_command.as_deref()
                        && let Some(msg)=snap.task(task_id).and_then(|task|task.messages.get(run.message_index))
                        && proj.queue["items"].as_array().is_some_and(|items|items.iter().any(|i|i["sourceCommandId"]==cmd)) {
                        proj.model_id=msg.model.clone();
                        proj.provider_id=msg.provider.clone();
                        deltas.extend(begin_user_turn_on_projection(proj,&msg.text,cmd,""));
                        proj.seq=from_seq;
                    }
                    // A fast worker may already have claimed the next prompt. Remove its
                    // queue row together with its Running event, not on the previous completion.
                    if status!=RunStatus::Completed {
                        proj.queue=followups::view(&snap,task_id);
                    }
                    match status {
                        RunStatus::Queued | RunStatus::Running | RunStatus::Paused => {
                            proj.phase = "running";
                            proj.last_error = None;
                            if let Some(turn) = proj.active_turn.as_mut() {
                                turn.run_id = run_id;
                            } else {
                                let turn_num = proj.next_row_id;
                                let header_id = alloc_row_id(proj);
                                let turn_id = format!("turn-{turn_num}");
                                let header = make_turn_header_row(
                                    header_id,
                                    &turn_id,
                                    "running",
                                    now,
                                    proj.seq + 1,
                                    None,
                                    None,
                                );
                                proj.rows.push(header.clone());
                                deltas.push(json!({ "op": "row.appended", "row": header }));
                                proj.active_turn = Some(ActiveTurnProjection {
                                    run_id,
                                    turn_id,
                                    header_row_id: header_id,
                                    started_at: now,
                                    reasoning_row_id: None,
                                    reasoning_text: String::new(),
                                    assistant_row_id: None,
                                    assistant_text: String::new(),
                                    tool_rows: HashMap::new(),
                                    subagent_rows: HashMap::new(),
                                });
                            }
                            proj.revision += 1;
                            deltas.push(json!({
                                "op": "state.updated",
                                "patch": {
                                    "revision": proj.revision,
                                    "control": build_control_json(proj),
                                    "inputRouting": build_input_routing_json(proj)
                                }
                            }));
                        }
                        RunStatus::Completed | RunStatus::Cancelled | RunStatus::Failed => {
                            let (turn_state, phase_str) = match status {
                                RunStatus::Completed => ("completedSuccess", "completedSuccess"),
                                RunStatus::Cancelled => {
                                    ("completedInterrupted", "completedInterrupted")
                                }
                                _ => ("failed", "error"),
                            };
                            proj.phase = phase_str;
                            proj.pending_interactions.clear();

                            if status == RunStatus::Failed {
                                let err_msg =
                                    detail.unwrap_or_else(|| "Agent run failed".to_string());
                                proj.last_error = Some(json!({
                                    "code": "fault.runtime.executionFailed",
                                    "message": err_msg,
                                    "recoverable": true,
                                    "at": now,
                                    "source": "provider"
                                }));
                            }

                            if let Some(turn) = proj.active_turn.take() {
                                if let Some(r_id) = turn.reasoning_row_id {
                                    let r_state = if status == RunStatus::Cancelled {
                                        "interrupted"
                                    } else {
                                        "complete"
                                    };
                                    let row = make_reasoning_row(
                                        r_id,
                                        &turn.turn_id,
                                        &turn.reasoning_text,
                                        r_state,
                                        turn.started_at,
                                        proj.seq + 1,
                                        Some(now.saturating_sub(turn.started_at)),
                                    );
                                    upsert_row_in_vec(&mut proj.rows, r_id, row.clone());
                                    deltas.push(json!({ "op": "row.upserted", "row": row }));
                                }
                                if let Some(a_id) = turn.assistant_row_id {
                                    let a_state = match status {
                                        RunStatus::Completed => "complete",
                                        RunStatus::Cancelled => "interrupted",
                                        _ => "failed",
                                    };
                                    let row = make_assistant_row(
                                        a_id,
                                        &turn.turn_id,
                                        &turn.assistant_text,
                                        a_state,
                                        &proj.model_id,
                                        turn.started_at,
                                        proj.seq + 1,
                                    );
                                    upsert_row_in_vec(&mut proj.rows, a_id, row.clone());
                                    deltas.push(json!({ "op": "row.upserted", "row": row }));
                                }
                                let header = make_turn_header_row(
                                    turn.header_row_id,
                                    &turn.turn_id,
                                    turn_state,
                                    turn.started_at,
                                    proj.seq + 1,
                                    Some(now),
                                    Some(proj.output_tokens),
                                );
                                upsert_row_in_vec(&mut proj.rows, turn.header_row_id, header.clone());
                                deltas.push(json!({ "op": "row.upserted", "row": header }));
                            }

                            proj.revision += 1;
                            deltas.push(json!({
                                "op": "state.updated",
                                "patch": {
                                    "revision": proj.revision,
                                    "control": build_control_json(proj),
                                    "inputRouting": build_input_routing_json(proj),
                                    "pendingInteractions": []
                                }
                            }));
                        }
                    }

                    if let Some(patch)=deltas.last_mut().and_then(|d|d.get_mut("patch")){
                        patch["queue"]=proj.queue.clone();
                    }
                    proj.seq += 1;
                    let to_seq = proj.seq;
                    let ws_path = proj.workspace_path.clone();
                    let summary = build_session_summary_json(proj, &ws_path);
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        deltas,
                    ));
                    outbound.extend(self.collect_index_upsert_frames_locked(
                        &mut guard,
                        &ws_path,
                        summary,
                    ));
                }

                StreamEvent::AttemptReset{run_id,task_id,..} | StreamEvent::PhaseBoundary{run_id,task_id} => {
                    let sid=self.session_id_for_task_locked(&mut guard,task_id,&ws_default,&default_tuple);
                    let Some(proj)=guard.sessions.get_mut(&sid) else{return};
                    let Some(turn)=proj.active_turn.as_mut().filter(|t|t.run_id==run_id) else{return};
                    let seq=proj.seq+1;
                    let boundary=matches!(ev,StreamEvent::PhaseBoundary{..});
                    let mut deltas=Vec::new();
                    if let StreamEvent::AttemptReset{text_bytes,reasoning_bytes,..}=ev{
                        turn.assistant_text.truncate(turn.assistant_text.len().saturating_sub(text_bytes));
                        turn.reasoning_text.truncate(turn.reasoning_text.len().saturating_sub(reasoning_bytes));
                    }
                    if let Some(id)=turn.assistant_row_id{
                        let row=make_assistant_row(id,&turn.turn_id,&turn.assistant_text,if boundary{"complete"}else{"streaming"},&proj.model_id,turn.started_at,seq);
                        upsert_row_in_vec(&mut proj.rows,id,row.clone());
                        deltas.push(json!({"op":"row.upserted","row":row}));
                    }
                    if let Some(id)=turn.reasoning_row_id{
                        let row=make_reasoning_row(id,&turn.turn_id,&turn.reasoning_text,if boundary{"complete"}else{"streaming"},turn.started_at,seq,None);
                        upsert_row_in_vec(&mut proj.rows,id,row.clone());
                        deltas.push(json!({"op":"row.upserted","row":row}));
                    }
                    if boundary{
                        turn.assistant_row_id=None;turn.assistant_text.clear();
                        turn.reasoning_row_id=None;turn.reasoning_text.clear();
                    }
                    if !deltas.is_empty(){
                        proj.seq=seq;
                        outbound.extend(self.collect_conv_delta_frames_locked(&mut guard,&sid,seq-1,seq,deltas));
                    }
                }
                StreamEvent::ReasoningDelta {
                    run_id,
                    task_id,
                    delta: text,
                } => {
                    if text.is_empty() || task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let now = now_ms();
                    proj.last_activity_at = now;
                    let from_seq = proj.seq;
                    let mut deltas = ensure_active_turn(proj, run_id, now);
                    let next_seq = proj.seq + 1;

                    let existing_r_id = proj.active_turn.as_ref().and_then(|t| t.reasoning_row_id);
                    if let Some(r_id) = existing_r_id {
                        if let Some(turn) = proj.active_turn.as_mut() {
                            turn.reasoning_text.push_str(&text);
                            let row = make_reasoning_row(
                                r_id,
                                &turn.turn_id,
                                &turn.reasoning_text,
                                "streaming",
                                turn.started_at,
                                next_seq,
                                None,
                            );
                            upsert_row_in_vec(&mut proj.rows, r_id, row);
                        }
                        deltas.push(json!({
                            "op": "row.delta",
                            "rowId": r_id,
                            "path": "text",
                            "append": text
                        }));
                    } else {
                        let r_id = alloc_row_id(proj);
                        if let Some(turn) = proj.active_turn.as_mut() {
                            turn.reasoning_row_id = Some(r_id);
                            turn.reasoning_text = text;
                            let row = make_reasoning_row(
                                r_id,
                                &turn.turn_id,
                                &turn.reasoning_text,
                                "streaming",
                                now,
                                next_seq,
                                None,
                            );
                            proj.rows.push(row.clone());
                            deltas.push(json!({ "op": "row.appended", "row": row }));
                        }
                    }

                    proj.seq = next_seq;
                    let to_seq = proj.seq;
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        deltas,
                    ));
                }

                StreamEvent::TextDelta {
                    run_id,
                    task_id,
                    delta: text,
                } => {
                    if text.is_empty() || task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let now = now_ms();
                    proj.last_activity_at = now;
                    let from_seq = proj.seq;
                    let mut deltas = ensure_active_turn(proj, run_id, now);
                    let next_seq = proj.seq + 1;

                    let existing_a_id = proj.active_turn.as_ref().and_then(|t| t.assistant_row_id);
                    if let Some(a_id) = existing_a_id {
                        let model_id = proj.model_id.clone();
                        if let Some(turn) = proj.active_turn.as_mut() {
                            turn.assistant_text.push_str(&text);
                            let row = make_assistant_row(
                                a_id,
                                &turn.turn_id,
                                &turn.assistant_text,
                                "streaming",
                                &model_id,
                                turn.started_at,
                                next_seq,
                            );
                            upsert_row_in_vec(&mut proj.rows, a_id, row);
                        }
                        deltas.push(json!({
                            "op": "row.delta",
                            "rowId": a_id,
                            "path": "text",
                            "append": text
                        }));
                    } else {
                        // Close any open streaming reasoning row before assistant output starts.
                        if let Some(turn) = proj.active_turn.as_ref()
                            && let Some(r_id) = turn.reasoning_row_id
                        {
                            let row = make_reasoning_row(
                                r_id,
                                &turn.turn_id,
                                &turn.reasoning_text,
                                "complete",
                                turn.started_at,
                                next_seq,
                                Some(now.saturating_sub(turn.started_at)),
                            );
                            upsert_row_in_vec(&mut proj.rows, r_id, row.clone());
                            deltas.push(json!({ "op": "row.upserted", "row": row }));
                        }

                        let a_id = alloc_row_id(proj);
                        let model_id = proj.model_id.clone();
                        if let Some(turn) = proj.active_turn.as_mut() {
                            turn.assistant_row_id = Some(a_id);
                            turn.assistant_text = text;
                            let row = make_assistant_row(
                                a_id,
                                &turn.turn_id,
                                &turn.assistant_text,
                                "streaming",
                                &model_id,
                                now,
                                next_seq,
                            );
                            proj.rows.push(row.clone());
                            deltas.push(json!({ "op": "row.appended", "row": row }));
                        }
                    }

                    proj.seq = next_seq;
                    let to_seq = proj.seq;
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        deltas,
                    ));
                }

                StreamEvent::ToolStart {
                    run_id,
                    task_id,
                    tool: name,
                    call_id: tool_call_id,
                } => {
                    let arguments = String::new();
                    if task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let now = now_ms();
                    proj.last_activity_at = now;
                    let from_seq = proj.seq;
                    let mut deltas = ensure_active_turn(proj, run_id, now);
                    let next_seq = proj.seq + 1;

                    // Finalize any current streaming assistant text so the tool card renders cleanly after it.
                    let model_id = proj.model_id.clone();
                    if let Some(turn) = proj.active_turn.as_mut()
                        && let Some(a_id) = turn.assistant_row_id.take()
                    {
                        let row = make_assistant_row(
                            a_id,
                            &turn.turn_id,
                            &turn.assistant_text,
                            "complete",
                            &model_id,
                            turn.started_at,
                            next_seq,
                        );
                        turn.assistant_text.clear();
                        upsert_row_in_vec(&mut proj.rows, a_id, row.clone());
                        deltas.push(json!({ "op": "row.upserted", "row": row }));
                    }

                    let row_id = alloc_row_id(proj);
                    if let Some(turn) = proj.active_turn.as_mut() {
                        turn.tool_rows.insert(
                            tool_call_id.clone(),
                            (row_id, name.clone(), arguments.clone(), now),
                        );
                        let row = make_tool_call_row(
                            row_id,
                            &turn.turn_id,
                            &tool_call_id,
                            &name,
                            "running",
                            &arguments,
                            None,
                            None,
                            None,
                            now,
                            next_seq,
                        );
                        proj.rows.push(row.clone());
                        deltas.push(json!({ "op": "row.appended", "row": row }));
                    }

                    proj.seq = next_seq;
                    let to_seq = proj.seq;
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        deltas,
                    ));
                }

                StreamEvent::ToolResult {
                    run_id,
                    task_id,
                    tool: name,
                    call_id: tool_call_id,
                    ok,
                    preview: output,
                } => {
                    let is_error = !ok;
                    if task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let now = now_ms();
                    proj.last_activity_at = now;
                    let from_seq = proj.seq;
                    let mut deltas = ensure_active_turn(proj, run_id, now);
                    let next_seq = proj.seq + 1;

                    let existing = proj
                        .active_turn
                        .as_ref()
                        .and_then(|t| t.tool_rows.get(&tool_call_id).cloned());
                    let (row_id, tool_name, input_text, started_at, is_new) = match existing {
                        Some((rid, tname, args, ts)) => (rid, tname, args, ts, false),
                        None => (alloc_row_id(proj), name, String::new(), now, true),
                    };

                    if let Some(turn) = proj.active_turn.as_mut() {
                        let status_str = if is_error { "error" } else { "success" };
                        let err_obj = if is_error {
                            Some(json!({
                                "code": "tool_error",
                                "message": truncate_str(&output, 500)
                            }))
                        } else {
                            None
                        };
                        let row = make_tool_call_row(
                            row_id,
                            &turn.turn_id,
                            &tool_call_id,
                            &tool_name,
                            status_str,
                            &input_text,
                            Some(&output),
                            err_obj,
                            None,
                            started_at,
                            next_seq,
                        );
                        if is_new {
                            proj.rows.push(row.clone());
                            deltas.push(json!({ "op": "row.appended", "row": row }));
                        } else {
                            upsert_row_in_vec(&mut proj.rows, row_id, row.clone());
                            deltas.push(json!({ "op": "row.upserted", "row": row }));
                        }
                    }

                    proj.seq = next_seq;
                    let to_seq = proj.seq;
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        deltas,
                    ));
                }

                StreamEvent::Usage {
                    run_id: _,
                    task_id,
                    usage,
                } => {
                    let input_tokens = usage.input_tokens;
                    let output_tokens = usage.output_tokens;
                    if task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let from_seq = proj.seq;
                    proj.input_tokens = proj.input_tokens.saturating_add(input_tokens);
                    proj.output_tokens = proj.output_tokens.saturating_add(output_tokens);
                    proj.seq += 1;
                    let to_seq = proj.seq;
                    let usage_json = build_usage_json(proj);
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        vec![json!({
                            "op": "state.updated",
                            "patch": { "usage": usage_json }
                        })],
                    ));
                }

                StreamEvent::ApprovalRequired {
                    run_id,
                    task_id,
                    request_id,
                    tool: tool_name,
                    summary,
                    preview_diff,
                } => {
                    if task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let now = now_ms();
                    proj.last_activity_at = now;
                    let from_seq = proj.seq;
                    let mut deltas = ensure_active_turn(proj, run_id, now);
                    let next_seq = proj.seq + 1;

                    let (anchor_row_id, tool_call_id) = proj
                        .active_turn
                        .as_ref()
                        .and_then(|t| {
                            t.tool_rows
                                .iter()
                                .find(|(_, (_, tname, _, _))| tname == &tool_name)
                                .map(|(cid, (rid, _, _, _))| (*rid, cid.clone()))
                        })
                        .unwrap_or_else(|| {
                            let rid = alloc_row_id(proj);
                            let cid = format!("approval-{request_id}");
                            if let Some(turn) = proj.active_turn.as_mut() {
                                turn.tool_rows.insert(
                                    cid.clone(),
                                    (rid, tool_name.clone(), summary.clone(), now),
                                );
                                let row = make_tool_call_row(
                                    rid,
                                    &turn.turn_id,
                                    &cid,
                                    &tool_name,
                                    "pendingApproval",
                                    &summary,
                                    None,
                                    None,
                                    Some(&request_id),
                                    now,
                                    next_seq,
                                );
                                proj.rows.push(row.clone());
                                deltas.push(json!({ "op": "row.appended", "row": row }));
                            }
                            (rid, cid)
                        });

                    proj.pending_interactions.push(PendingInteractionRecord {
                        interaction_id: request_id,
                        tool_call_id,
                        tool_name,
                        summary,
                        preview_diff,
                        anchor_row_id,
                        created_at: now,
                    });
                    proj.revision += 1;
                    proj.seq = next_seq;
                    let to_seq = proj.seq;
                    let interactions = build_pending_interactions_json(proj);
                    deltas.push(json!({
                        "op": "state.updated",
                        "patch": {
                            "revision": proj.revision,
                            "pendingInteractions": interactions
                        }
                    }));
                    let ws_path = proj.workspace_path.clone();
                    let summary_json = build_session_summary_json(proj, &ws_path);
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        deltas,
                    ));
                    outbound.extend(self.collect_index_upsert_frames_locked(
                        &mut guard,
                        &ws_path,
                        summary_json,
                    ));
                }

                StreamEvent::ApprovalResolved {
                    run_id: _,
                    task_id,
                    request_id,
                    allowed: _,
                } => {
                    if task_id == 0 {
                        return;
                    }
                    let sid = self.session_id_for_task_locked(
                        &mut guard,
                        task_id,
                        &ws_default,
                        &default_tuple,
                    );
                    let Some(proj) = guard.sessions.get_mut(&sid) else {
                        return;
                    };
                    let from_seq = proj.seq;
                    proj.pending_interactions
                        .retain(|i| i.interaction_id != request_id);
                    proj.revision += 1;
                    let rev = proj.revision;
                    proj.seq += 1;
                    let to_seq = proj.seq;
                    let interactions = build_pending_interactions_json(proj);
                    let ws_path = proj.workspace_path.clone();
                    let summary_json = build_session_summary_json(proj, &ws_path);
                    outbound.extend(self.collect_conv_delta_frames_locked(
                        &mut guard,
                        &sid,
                        from_seq,
                        to_seq,
                        vec![json!({
                            "op": "state.updated",
                            "patch": {
                                "revision": rev,
                                "pendingInteractions": interactions
                            }
                        })],
                    ));
                    outbound.extend(self.collect_index_upsert_frames_locked(
                        &mut guard,
                        &ws_path,
                        summary_json,
                    ));
                }

                StreamEvent::Subagent { event, .. } => {
                    subagents::apply_event(
                        self,
                        &mut guard,
                        event,
                        &ws_default,
                        &default_tuple,
                        &mut outbound,
                    );
                }

                StreamEvent::ProviderFailover { .. }
                | StreamEvent::HookResult { .. }
                | StreamEvent::CheckpointCreated { .. } => {}
            }
        }

        for ev in outbound {
            self.emit_outbound(ev.event_name, ev.payload);
        }
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn apply_approval_mode(&self, mode: Mode) {
        if let Some(rt) = &self.runtime {
            let am = match mode {
                Mode::Auto => ApprovalMode::Auto,
                Mode::Plan => ApprovalMode::Plan,
                _ => ApprovalMode::Ask,
            };
            rt.approval().set_mode(am);
        }
    }

    fn submit_to_core_store(
        &self,
        task_id: u64,
        text: &str,
        workspace_path: &str,
        provider_id: &str,
        model_id: &str,
        effort: Effort,
        mode: Mode,
    ) -> Result<u64, String> {
        let mut guard = self
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sub = Submission {
            id: task_id,
            text: text.to_string(),
            project: workspace_path.to_string(),
            provider: provider_id.to_string(),
            model: model_id.to_string(),
            effort,
            mode,
            references: String::new(),
            file: String::new(),
        };
        guard
            .update_with(|w| w.submit_with_custom_project(sub, true))
            .map_err(|f| format!("store submit failed: {f:?}"))
    }

    fn stop_session_by_id(&self, session_id: &str) -> u64 {
        let (run_id, task_id, rev) = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let proj = guard.sessions.get(session_id);
            (
                proj.and_then(|p| p.active_turn.as_ref().map(|t| t.run_id)),
                proj.and_then(|p| p.task_id),
                proj.map(|p| p.revision).unwrap_or(1),
            )
        };
        if let Some(rt) = &self.runtime {
            if let Some(rid) = run_id
                && rid > 0
            {
                rt.request_cancel(rid);
            } else if let Some(tid) = task_id
                && let Ok(sg) = self.store.lock()
                && let Some(active) = sg.snapshot().active_run_for_task(tid)
            {
                let rid=active.id;
                drop(sg);
                rt.request_cancel(rid);
            }
        }
        rev
    }

    fn record_ack(&self, session_id: Option<String>, command_id: &str, ack: &Value) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.command_acks.len() > 512 {
            guard.command_acks.clear();
        }
        guard
            .command_acks
            .insert((session_id, command_id.to_string()), ack.clone());
    }

    fn session_revision(&self, sid: &str) -> u64 {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.sessions.get(sid).map(|p| p.revision).unwrap_or(1)
    }

    fn session_watermark(&self, sid: &str) -> (u64, String) {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.sessions.get(sid) {
            Some(p) => (p.seq, p.log_epoch.clone()),
            None => (0, guard.epoch_prefix.clone()),
        }
    }

    fn session_token_usage(&self, sid: &str) -> Value {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (inp, out) = guard
            .sessions
            .get(sid)
            .map(|p| (p.input_tokens, p.output_tokens))
            .unwrap_or((0, 0));
        json!({
            "inputTokens": inp,
            "outputTokens": out,
            "totalTokens": inp.saturating_add(out)
        })
    }

    fn session_id_for_task_locked(
        &self,
        guard: &mut BridgeInner,
        task_id: u64,
        ws_default: &str,
        default_tuple: &(String, String, String),
    ) -> String {
        if let Some(sid) = guard.task_to_session.get(&task_id) {
            return sid.clone();
        }
        let sid = self.projects.session_id_for_task(task_id);
        self.ensure_session_loaded_locked(guard, &sid, ws_default, default_tuple);
        guard.task_to_session.insert(task_id, sid.clone());
        sid
    }

    fn hydrate_all_store_tasks_locked(
        &self,
        guard: &mut BridgeInner,
        ws_default: &str,
        default_tuple: &(String, String, String),
    ) {
        let snap = {
            let sg = self
                .store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sg.snapshot()
        };
        for task in &snap.tasks {
            if task.archived {
                continue;
            }
            if guard.task_to_session.contains_key(&task.id) {
                continue;
            }
            let sid = self.projects.session_id_for_task(task.id);
            if !guard.sessions.contains_key(&sid) {
                let mut proj = projection_from_store_task(
                    &sid,
                    task,
                    ws_default,
                    &guard.epoch_prefix,
                    default_tuple,
                );
                proj.queue=followups::view(&snap,task.id);
                guard.sessions.insert(sid.clone(), proj);
            }
            guard.task_to_session.insert(task.id, sid);
        }
    }

    fn ensure_session_loaded_locked(
        &self,
        guard: &mut BridgeInner,
        session_id: &str,
        ws_default: &str,
        default_tuple: &(String, String, String),
    ) {
        if guard.sessions.contains_key(session_id) {
            return;
        }
        if let Some(tid) = self.projects.core_task_id_for_session(session_id) {
            let snapshot = {
                let sg = self
                    .store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                sg.snapshot()
            };
            if let Some(task) = snapshot.task(tid) {
                let mut proj = projection_from_store_task(
                    session_id,
                    &task,
                    ws_default,
                    &guard.epoch_prefix,
                    default_tuple,
                );
                proj.queue=followups::view(&snapshot,tid);
                guard.task_to_session.insert(tid, session_id.to_string());
                guard.sessions.insert(session_id.to_string(), proj);
                return;
            }
        }
        let proj = new_empty_projection(
            session_id.to_string(),
            None,
            ws_default.to_string(),
            &guard.epoch_prefix,
            default_tuple.clone(),
        );
        guard.sessions.insert(session_id.to_string(), proj);
    }

    fn collect_conv_delta_frames_locked(
        &self,
        guard: &mut BridgeInner,
        session_id: &str,
        from_seq: u64,
        to_seq: u64,
        deltas: Vec<Value>,
    ) -> Vec<OutboundAgentEvent> {
        if deltas.is_empty() {
            return Vec::new();
        }
        let target_topic = format!("conversation/{session_id}");
        let mut out = Vec::new();
        for sub in guard.conv_subs.values_mut() {
            if sub.topic != target_topic {
                continue;
            }
            let ordinal = sub.next_ordinal;
            sub.next_ordinal += 1;
            let logical = json!({
                "topic": sub.topic,
                "subscriptionId": sub.subscription_id,
                "fromSeq": from_seq,
                "toSeq": to_seq,
                "sentAt": now_ms(),
                "payload": {
                    "kind": "deltas",
                    "deltas": deltas
                }
            });
            out.push(OutboundAgentEvent {
                event_name: "onDynamicConversationFrame",
                payload: wrap_wire_complete(
                    "online",
                    self.next_frame_id(),
                    ordinal,
                    &sub.topic,
                    &sub.subscription_id,
                    logical,
                ),
            });
        }
        out
    }

    fn collect_index_upsert_frames_locked(
        &self,
        guard: &mut BridgeInner,
        ws_path: &str,
        summary: Value,
    ) -> Vec<OutboundAgentEvent> {
        let mut out = Vec::new();
        let target_topic = format!("sessions-index/{ws_path}");
        for sub in guard.index_subs.values_mut() {
            if sub.topic != target_topic {
                continue;
            }
            let ordinal = sub.next_ordinal;
            sub.next_ordinal += 1;
            let logical = json!({
                "topic": sub.topic,
                "subscriptionId": sub.subscription_id,
                "fromSeq": ordinal.saturating_sub(1),
                "toSeq": ordinal,
                "sentAt": now_ms(),
                "payload": {
                    "kind": "deltas",
                    "deltas": [{
                        "op": "session.upserted",
                        "session": summary
                    }]
                }
            });
            out.push(OutboundAgentEvent {
                event_name: "onDynamicSessionsIndexFrame",
                payload: wrap_wire_complete(
                    "online",
                    self.next_frame_id(),
                    ordinal,
                    &sub.topic,
                    &sub.subscription_id,
                    logical,
                ),
            });
        }
        out
    }

    fn collect_index_remove_frames_locked(
        &self,
        guard: &mut BridgeInner,
        ws_path: &str,
        session_id: &str,
    ) -> Vec<OutboundAgentEvent> {
        let mut out = Vec::new();
        let target_topic = format!("sessions-index/{ws_path}");
        for sub in guard.index_subs.values_mut() {
            if sub.topic != target_topic {
                continue;
            }
            let ordinal = sub.next_ordinal;
            sub.next_ordinal += 1;
            let logical = json!({
                "topic": sub.topic,
                "subscriptionId": sub.subscription_id,
                "fromSeq": ordinal.saturating_sub(1),
                "toSeq": ordinal,
                "sentAt": now_ms(),
                "payload": {
                    "kind": "deltas",
                    "deltas": [{
                        "op": "session.removed",
                        "sessionId": session_id
                    }]
                }
            });
            out.push(OutboundAgentEvent {
                event_name: "onDynamicSessionsIndexFrame",
                payload: wrap_wire_complete(
                    "online",
                    self.next_frame_id(),
                    ordinal,
                    &sub.topic,
                    &sub.subscription_id,
                    logical,
                ),
            });
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Pure projection & V4 JSON builders
// ---------------------------------------------------------------------------

fn new_empty_projection(
    session_id: String,
    task_id: Option<u64>,
    workspace_path: String,
    epoch_prefix: &str,
    default_tuple: (String, String, String),
) -> SessionProjection {
    let now = now_ms();
    SessionProjection {
        log_epoch: format!("{epoch_prefix}-{session_id}"),
        session_id,
        task_id,
        workspace_path,
        seq: 1,
        revision: 1,
        next_row_id: 1,
        title: String::new(),
        title_source: "default",
        provider_id: default_tuple.0,
        model_id: default_tuple.1,
        thought: default_tuple.2,
        collab_mode: "build".to_string(),
        plan_enabled: false,
        phase: "draft",
        last_error: None,
        queue:json!({"items":[],"autoDrain":true}),
        rows: Vec::new(),
        pending_interactions: Vec::new(),
        active_turn: None,
        input_tokens: 0,
        output_tokens: 0,
        created_at: now,
        last_activity_at: now,
    }
}

fn projection_from_store_task(
    session_id: &str,
    task: &Task,
    ws_default: &str,
    epoch_prefix: &str,
    default_tuple: &(String, String, String),
) -> SessionProjection {
    let ws = if Path::new(&task.project).is_absolute() {
        task.project.clone()
    } else {
        ws_default.to_string()
    };
    let mut proj = new_empty_projection(
        session_id.to_string(),
        Some(task.id),
        ws,
        epoch_prefix,
        default_tuple.clone(),
    );
    proj.title = task.title.clone();
    proj.title_source = if task.title.is_empty() {
        "default"
    } else {
        "generated"
    };

    let mut current_turn_id = "turn-0".to_string();
    let mut turn_counter: u64 = 0;

    for msg in &task.messages {
        let ts_ms = msg.created.saturating_mul(1000).max(1);
        if proj.created_at == proj.last_activity_at && !task.messages.is_empty() {
            proj.created_at = ts_ms;
        }
        proj.last_activity_at = ts_ms;
        if !msg.provider.is_empty() {
            proj.provider_id = msg.provider.clone();
        }
        if !msg.model.is_empty() {
            proj.model_id = msg.model.clone();
        }
        if let Some(u) = msg.usage {
            proj.input_tokens = proj.input_tokens.saturating_add(u.input_tokens);
            proj.output_tokens = proj.output_tokens.saturating_add(u.output_tokens);
        }

        match msg.role {
            MessageRole::User => {
                turn_counter += 1;
                current_turn_id = format!("turn-{turn_counter}");
                let h_id = alloc_row_id(&mut proj);
                proj.rows.push(make_turn_header_row(
                    h_id,
                    &current_turn_id,
                    "completedSuccess",
                    ts_ms,
                    proj.seq,
                    Some(ts_ms),
                    None,
                ));
                let u_id = alloc_row_id(&mut proj);
                proj.rows.push(make_user_input_row(
                    u_id,
                    &current_turn_id,
                    &msg.text,
                    ts_ms,
                    proj.seq,
                ));
            }
            MessageRole::Assistant => {
                if let Some(r_text) = msg.reasoning.as_deref()
                    && !r_text.is_empty()
                {
                    let r_id = alloc_row_id(&mut proj);
                    proj.rows.push(make_reasoning_row(
                        r_id,
                        &current_turn_id,
                        r_text,
                        "complete",
                        ts_ms,
                        proj.seq,
                        None,
                    ));
                }
                if !msg.text.is_empty() {
                    let a_id = alloc_row_id(&mut proj);
                    proj.rows.push(make_assistant_row(
                        a_id,
                        &current_turn_id,
                        &msg.text,
                        "complete",
                        &msg.model,
                        ts_ms,
                        proj.seq,
                    ));
                }
            }
            MessageRole::Tool => {
                let t_id = alloc_row_id(&mut proj);
                let tool_name = msg.tool_name.as_deref().unwrap_or("tool");
                let call_id = msg
                    .tool_call_id
                    .clone()
                    .unwrap_or_else(|| format!("call-{t_id}"));
                proj.rows.push(make_tool_call_row(
                    t_id,
                    &current_turn_id,
                    &call_id,
                    tool_name,
                    "success",
                    "",
                    Some(&msg.text),
                    None,
                    None,
                    ts_ms,
                    proj.seq,
                ));
            }
        }
    }

    proj.phase = if proj.rows.is_empty() {
        "draft"
    } else {
        "completedSuccess"
    };
    proj
}

fn alloc_row_id(proj: &mut SessionProjection) -> u64 {
    let id = proj.next_row_id;
    proj.next_row_id += 1;
    id
}

fn ensure_active_turn(proj: &mut SessionProjection, run_id: u64, now: u64) -> Vec<Value> {
    if let Some(turn) = proj.active_turn.as_mut() {
        if turn.run_id == 0 {
            turn.run_id = run_id;
        }
        return Vec::new();
    }
    let header_id = alloc_row_id(proj);
    let turn_id = format!("turn-{header_id}");
    let header = make_turn_header_row(header_id, &turn_id, "running", now, proj.seq + 1, None, None);
    proj.rows.push(header.clone());
    proj.phase = "running";
    proj.active_turn = Some(ActiveTurnProjection {
        run_id,
        turn_id,
        header_row_id: header_id,
        started_at: now,
        reasoning_row_id: None,
        reasoning_text: String::new(),
        assistant_row_id: None,
        assistant_text: String::new(),
        tool_rows: HashMap::new(),
        subagent_rows: HashMap::new(),
    });
    vec![json!({ "op": "row.appended", "row": header })]
}

fn begin_user_turn_on_projection(
    proj: &mut SessionProjection,
    text: &str,
    command_id: &str,
    _client_id: &str,
) -> Vec<Value> {
    let now = now_ms();
    proj.last_activity_at = now;
    proj.phase = "running";
    proj.last_error = None;
    proj.revision += 1;
    proj.seq += 1;

    let header_id = alloc_row_id(proj);
    let turn_id = format!("turn-{header_id}");
    let mut header = make_turn_header_row(header_id, &turn_id, "running", now, proj.seq, None, None);
    if let Some(obj) = header.as_object_mut() {
        obj.insert("sourceCommandId".into(), Value::String(command_id.to_string()));
    }
    let user_id = alloc_row_id(proj);
    let user_row = make_user_input_row(user_id, &turn_id, text, now, proj.seq);

    proj.rows.push(header.clone());
    proj.rows.push(user_row.clone());
    proj.active_turn = Some(ActiveTurnProjection {
        run_id: 0,
        turn_id,
        header_row_id: header_id,
        started_at: now,
        reasoning_row_id: None,
        reasoning_text: String::new(),
        assistant_row_id: None,
        assistant_text: String::new(),
        tool_rows: HashMap::new(),
        subagent_rows: HashMap::new(),
    });

    vec![
        json!({ "op": "row.appended", "row": header }),
        json!({ "op": "row.appended", "row": user_row }),
        json!({
            "op": "state.updated",
            "patch": {
                "revision": proj.revision,
                "control": build_control_json(proj),
                "inputRouting": build_input_routing_json(proj),
                "config": build_config_json(proj),
                "meta": {
                    "title": proj.title,
                    "titleSource": proj.title_source
                }
            }
        }),
    ]
}

fn make_turn_header_row(
    row_id: u64,
    turn_id: &str,
    state: &str,
    started_at: u64,
    seq: u64,
    ended_at: Option<u64>,
    output_tokens: Option<u64>,
) -> Value {
    let mut obj = json!({
        "rowId": row_id,
        "turnId": turn_id,
        "entityId": format!("ent-header-{row_id}"),
        "productTurnId": turn_id,
        "createdAt": started_at,
        "createdAtSeq": seq,
        "kind": "turnHeader",
        "origin": "userInput",
        "executionKind": "agent",
        "state": state,
        "startedAt": started_at
    });
    if let Some(end) = ended_at {
        obj["endedAt"] = json!(end);
        obj["activeMs"] = json!(end.saturating_sub(started_at));
    }
    if let Some(toks) = output_tokens {
        obj["outputTokens"] = json!(toks);
    }
    obj
}

fn make_user_input_row(row_id: u64, turn_id: &str, text: &str, created_at: u64, seq: u64) -> Value {
    json!({
        "rowId": row_id,
        "turnId": turn_id,
        "entityId": format!("ent-user-{row_id}"),
        "productTurnId": turn_id,
        "createdAt": created_at,
        "createdAtSeq": seq,
        "kind": "userInput",
        "text": text,
        "origin": "realUser"
    })
}

fn make_reasoning_row(
    row_id: u64,
    turn_id: &str,
    text: &str,
    state: &str,
    created_at: u64,
    seq: u64,
    duration_ms: Option<u64>,
) -> Value {
    let mut obj = json!({
        "rowId": row_id,
        "turnId": turn_id,
        "entityId": format!("ent-reason-{row_id}"),
        "productTurnId": turn_id,
        "createdAt": created_at,
        "createdAtSeq": seq,
        "kind": "reasoning",
        "text": text,
        "state": state
    });
    if let Some(ms) = duration_ms {
        obj["durationMs"] = json!(ms);
    }
    obj
}

fn make_assistant_row(
    row_id: u64,
    turn_id: &str,
    text: &str,
    state: &str,
    model: &str,
    created_at: u64,
    seq: u64,
) -> Value {
    let mut obj = json!({
        "rowId": row_id,
        "turnId": turn_id,
        "entityId": format!("ent-asst-{row_id}"),
        "productTurnId": turn_id,
        "createdAt": created_at,
        "createdAtSeq": seq,
        "kind": "assistantText",
        "text": text,
        "state": state
    });
    if !model.is_empty() {
        obj["model"] = json!(model);
    }
    obj
}

#[allow(clippy::too_many_arguments)]
fn make_tool_call_row(
    row_id: u64,
    turn_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    status: &str,
    input_text: &str,
    output_text: Option<&str>,
    error: Option<Value>,
    approval_interaction_id: Option<&str>,
    created_at: u64,
    seq: u64,
) -> Value {
    let mut obj = json!({
        "rowId": row_id,
        "turnId": turn_id,
        "entityId": format!("ent-tool-{row_id}"),
        "productTurnId": turn_id,
        "createdAt": created_at,
        "createdAtSeq": seq,
        "kind": "toolCall",
        "toolCallId": tool_call_id,
        "toolName": tool_name,
        "status": status,
        "inputText": input_text
    });
    if let Some(out) = output_text {
        obj["output"] = json!({ "text": out });
    }
    if let Some(err) = error {
        obj["error"] = err;
    }
    if let Some(aid) = approval_interaction_id {
        obj["approvalInteractionId"] = json!(aid);
    }
    obj
}

fn upsert_row_in_vec(rows: &mut Vec<Value>, row_id: u64, row: Value) {
    if let Some(slot) = rows
        .iter_mut()
        .find(|r| r.get("rowId").and_then(Value::as_u64) == Some(row_id))
    {
        *slot = row;
    } else {
        rows.push(row);
    }
}

fn build_control_json(proj: &SessionProjection) -> Value {
    let is_running = proj.phase == "running";
    let session_ended = matches!(proj.phase, "completedSuccess" | "completedInterrupted");
    let active_works = if let Some(turn) = &proj.active_turn {
        vec![json!({
            "kind": "primaryTurn",
            "foregroundExecutionId": format!("run-{}", turn.run_id),
            "startedAt": turn.started_at
        })]
    } else {
        Vec::new()
    };
    json!({
        "phase": proj.phase,
        "sessionEnded": session_ended,
        "canStop": is_running,
        "stopState": if is_running { "stoppable" } else { "idle" },
        "stopTargetKind": "assistant",
        "activeWorks": active_works,
        "lastError": proj.last_error,
        "apiRetry": Value::Null
    })
}

fn build_input_routing_json(proj: &SessionProjection) -> Value {
    if proj.phase == "running" {
        json!({ "mode": "enqueue" })
    } else {
        json!({ "mode": "startNow" })
    }
}

fn build_config_json(proj: &SessionProjection) -> Value {
    let mut cfg = json!({
        "provider": proj.provider_id,
        "model": proj.model_id,
        "thought": proj.thought,
        "thoughtLevels": ["low", "medium", "high", "max"],
        "followupMode": "queue",
        "mode": proj.collab_mode,
        "planEnabled": proj.plan_enabled
    });
    if !proj.provider_id.is_empty() && !proj.model_id.is_empty() {
        cfg["modelSelection"] = json!({
            "providerId": proj.provider_id,
            "modelId": proj.model_id,
            "options": { "reasoningLevel": proj.thought }
        });
    }
    cfg
}

fn build_usage_json(proj: &SessionProjection) -> Value {
    json!({
        "contextWindow": Value::Null,
        "cumulative": {
            "inputTokens": proj.input_tokens,
            "outputTokens": proj.output_tokens,
            "cacheReadTokens": 0,
            "cacheWriteTokens": 0
        }
    })
}

fn build_pending_interactions_json(proj: &SessionProjection) -> Value {
    let items: Vec<Value> = proj
        .pending_interactions
        .iter()
        .map(|rec| {
            json!({
                "interactionId": rec.interaction_id,
                "kind": "permission",
                "anchorRowId": rec.anchor_row_id,
                "createdAt": rec.created_at,
                "payload": {
                    "kind": "permission",
                    "toolCallId": rec.tool_call_id,
                    "toolName": rec.tool_name,
                    "summary": rec.summary,
                    "detail": { "diff": rec.preview_diff },
                    "freeText": true,
                    "options": [
                        { "optionId": "allowOnce", "label": "Allow once", "kind": "allowOnce" },
                        { "optionId": "allowAlways", "label": "Allow for session", "kind": "allowAlways" },
                        { "optionId": "deny", "label": "Deny", "kind": "deny" }
                    ]
                }
            })
        })
        .collect();
    Value::Array(items)
}

fn build_snapshot_json(proj: &SessionProjection) -> Value {
    let total = proj.rows.len();
    let window_start = total.saturating_sub(60);
    let window = proj.rows[window_start..].to_vec();
    let first_row_id = proj
        .rows
        .first()
        .and_then(|r| r.get("rowId").and_then(Value::as_u64));

    json!({
        "runtimeInitialization": { "status": "ready", "attemptId": "init-1" },
        "protocolVersion": 1,
        "sessionId": proj.session_id,
        "logEpoch": proj.log_epoch,
        "seq": proj.seq,
        "revision": proj.revision,
        "control": build_control_json(proj),
        "availability": {
            "fork": { "allowed": false, "reasonCode": "unsupported" },
            "compact": { "allowed": false, "reasonCode": "unsupported" },
            "switchModelConfig": { "allowed": true },
            "setFollowupMode": { "allowed": true },
            "queueEdit": { "allowed": true },
            "sendQueuedNow": { "allowed": false, "reasonCode": "unsupported" },
            "pauseGoal": { "allowed": false, "reasonCode": "unsupported" },
            "resumeGoal": { "allowed": false, "reasonCode": "unsupported" }
        },
        "inputRouting": build_input_routing_json(proj),
        "meta": {
            "title": proj.title,
            "titleSource": proj.title_source
        },
        "config": build_config_json(proj),
        "modelTransition": Value::Null,
        "usage": build_usage_json(proj),
        "queue": proj.queue,
        "pendingInteractions": build_pending_interactions_json(proj),
        "pendingCommands": [],
        "backgroundWorks": [],
        "goal": Value::Null,
        "plan": Value::Null,
        "workspaceHookAdmission": Value::Null,
        "rows": {
            "window": window,
            "totalCount": total,
            "firstRowId": first_row_id
        }
    })
}

fn build_session_summary_json(proj: &SessionProjection, workspace_id: &str) -> Value {
    let session_ended = matches!(proj.phase, "completedSuccess" | "completedInterrupted");
    let mut obj = json!({
        "sessionId": proj.session_id,
        "workspaceId": workspace_id,
        "title": proj.title,
        "titleSource": proj.title_source,
        "lastOutcome": phase_to_outcome(proj.phase),
        "phase": proj.phase,
        "sessionEnded": session_ended,
        "hasBackgroundWork": false,
        "lastActivityAt": proj.last_activity_at,
        "createdAt": proj.created_at
    });
    if let Some(first_int) = proj.pending_interactions.first() {
        obj["pendingInteraction"] = json!({
            "interactionId": first_int.interaction_id,
            "kind": "permission",
            "toolName": first_int.tool_name
        });
        obj["pendingInteractionSummary"] = json!({
            "permissionCount": proj.pending_interactions.len(),
            "userInputCount": 0
        });
    }
    obj
}

fn phase_to_outcome(phase: &str) -> &'static str {
    match phase {
        "error" => "error",
        "completedInterrupted" => "interrupted",
        _ => "completed",
    }
}

fn wrap_wire_complete(
    delivery_kind: &str,
    logical_frame_id: String,
    ordinal: u64,
    topic: &str,
    subscription_id: &str,
    frame: Value,
) -> Value {
    json!({
        "wireVersion": V4_WIRE_VERSION,
        "kind": "complete",
        "deliveryKind": delivery_kind,
        "logicalFrameId": logical_frame_id,
        "logicalFrameOrdinal": ordinal.max(1),
        "topic": topic,
        "subscriptionId": subscription_id,
        "frame": frame
    })
}

fn extract_workspace_key(arg0: &Value, default_ws: &str) -> String {
    arg0.get("workspacePath")
        .or_else(|| arg0.get("workspaceKey"))
        .or_else(|| arg0.get("workspace").and_then(|w| w.get("workspacePath")))
        .or_else(|| arg0.get("workspaceId"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_ws.to_string())
}

fn extract_selection(
    sel: Option<&Value>,
    fallback: &(String, String, String),
) -> (String, String, String, Effort) {
    let provider_id = sel
        .and_then(|s| s.get("providerId").or_else(|| s.get("provider")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.0.clone());
    let model_id = sel
        .and_then(|s| s.get("modelId").or_else(|| s.get("model")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.1.clone());
    let thought = sel
        .and_then(|s| {
            s.get("options")
                .and_then(|o| o.get("reasoningLevel"))
                .or_else(|| s.get("thought"))
                .or_else(|| s.get("thoughtLevel"))
        })
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.2.clone());
    let effort = match thought.to_ascii_lowercase().as_str() {
        "low" => Effort::Low,
        "medium" => Effort::Medium,
        "high" => Effort::High,
        _ => Effort::Max,
    };
    (provider_id, model_id, thought, effort)
}

fn extract_mode(payload: &Value) -> (String, bool, Mode) {
    let plan_enabled = payload
        .get("planEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or(if plan_enabled { "plan" } else { "build" });
    let core_mode = if plan_enabled {
        Mode::Plan
    } else {
        collab_str_to_core_mode(raw_mode)
    };
    (raw_mode.to_string(), plan_enabled, core_mode)
}

fn collab_str_to_core_mode(raw: &str) -> Mode {
    match raw.to_ascii_lowercase().as_str() {
        "plan" => Mode::Plan,
        "yolo" | "auto" | "fullaccess" | "full_access" => Mode::Auto,
        "ask" | "guarded" => Mode::Ask,
        "question" => Mode::Question,
        _ => Mode::Code,
    }
}

fn summarize_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("New chat");
    let clipped: String = line.chars().take(60).collect();
    clipped
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn first_arg(args: &Value) -> &Value {
    match args.as_array() {
        Some(arr) => arr.first().unwrap_or(&Value::Null),
        None => args,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn load_v4_slash_commands(workspace: &Path) -> Vec<Value> {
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
            let desc = std::fs::read_to_string(&path)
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
                "description": desc,
                "source": "custom"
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

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_bridge() -> (tempfile::TempDir, Arc<AgentBridge>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).expect("mkdir ws");
        let store = Arc::new(Mutex::new(Store::open(&state_dir).expect("store")));
        let web_providers = Arc::new(WebProviderStore::open(&ws, &state_dir).expect("web prov"));
        let core_providers = Arc::new(Mutex::new(
            CoreProviderStore::open(&state_dir).expect("core prov"),
        ));
        let projects =
            Arc::new(ProjectStore::open(&state_dir, ws.clone()).expect("project store"));
        let bridge = AgentBridge::new(ws, store, web_providers, Some(core_providers), projects, None);
        (dir, bridge)
    }

    #[test]
    fn hello_and_subscribe_emit_valid_v4_wire_frames() {
        let (_dir, bridge) = test_bridge();

        let (hello, evs) = bridge.dispatch("helloConversationV4", &Value::Null).expect("hello");
        assert!(evs.is_empty());
        assert_eq!(hello["kind"], "hello");
        assert_eq!(hello["protocolVersion"], 3);
        assert_eq!(hello["clientMode"], "desktop-continuous");
        assert_eq!(hello["deliveryProfile"], "continuous");

        let (ack, post) = bridge
            .dispatch("subscribeConversationV4", &json!([{ "sessionId": "draft-1" }]))
            .expect("subscribe");
        let sub_id = ack["ack"]["subscriptionId"].as_str().expect("sub_id");
        assert_eq!(ack["ack"]["mode"], "snapshot");
        assert_eq!(post.len(), 1);
        assert_eq!(post[0].event_name, "onDynamicConversationFrame");
        assert_eq!(post[0].payload["wireVersion"], 3);
        assert_eq!(post[0].payload["kind"], "complete");
        assert_eq!(post[0].payload["deliveryKind"], "initial");
        assert_eq!(post[0].payload["logicalFrameOrdinal"], 1);
        assert_eq!(post[0].payload["subscriptionId"], sub_id);
        assert_eq!(post[0].payload["frame"]["payload"]["kind"], "snapshot");
        assert_eq!(
            post[0].payload["frame"]["payload"]["snapshot"]["protocolVersion"],
            1
        );
    }

    #[test]
    fn create_session_and_runtime_stream_events_emit_live_deltas() {
        let (_dir, bridge) = test_bridge();
        let mut rx = bridge.subscribe_outbound();

        let (ack, _) = bridge
            .dispatch(
                "sendConversationCommandV4",
                &json!([{
                    "envelope": {
                        "commandId": "cmd-1",
                        "clientId": "web-1",
                        "sessionId": null,
                        "type": "createSession",
                        "payload": {
                            "firstInput": {
                                "text": "Hello ZCode",
                                "modelSelection": {
                                    "providerId": "new-provider",
                                    "modelId": "deepseek-v4.1-flash-1214",
                                    "options": { "reasoningLevel": "high" }
                                }
                            }
                        }
                    }
                }]),
            )
            .expect("createSession");
        assert_eq!(ack["status"], "accepted");
        let sid = ack["result"]["sessionId"].as_str().expect("sessionId").to_string();
        let tid: u64 = sid.parse().expect("numeric task id");

        let (_sub_ack, sub_post) = bridge
            .dispatch("subscribeConversationV4", &json!([{ "sessionId": sid }]))
            .expect("subscribe");
        assert_eq!(sub_post.len(), 1);

        bridge.on_runtime_event(StreamEvent::ReasoningDelta {
            run_id: 7,
            task_id: tid,
            delta: "Thinking...".into(),
        });
        bridge.on_runtime_event(StreamEvent::TextDelta {
            run_id: 7,
            task_id: tid,
            delta: "Hi there!".into(),
        });
        bridge.on_runtime_event(StreamEvent::RunStatus {
            run_id: 7,
            task_id: tid,
            status: RunStatus::Completed,
            detail: None,
        });

        let ev1 = rx.try_recv().expect("reasoning frame");
        assert_eq!(ev1.event_name, "onDynamicConversationFrame");
        assert_eq!(ev1.payload["frame"]["payload"]["kind"], "deltas");

        let ev2 = rx.try_recv().expect("text frame");
        assert_eq!(ev2.event_name, "onDynamicConversationFrame");

        let ev3 = rx.try_recv().expect("completed frame");
        assert_eq!(ev3.event_name, "onDynamicConversationFrame");

        let range = bridge
            .dispatch("conversationRowsRangeV4", &json!([{ "sessionId": sid }]))
            .expect("rowsRange")
            .0;
        let rows = range["rows"].as_array().expect("rows");
        assert!(rows.iter().any(|r| r["kind"] == "userInput" && r["text"] == "Hello ZCode"));
        assert!(rows.iter().any(|r| r["kind"] == "reasoning" && r["state"] == "complete"));
        assert!(rows.iter().any(|r| r["kind"] == "assistantText" && r["text"] == "Hi there!" && r["state"] == "complete"));
    }
}

