#![forbid(unsafe_code)]

pub mod provider_router;
pub mod subagent_runner;

use provider_router::{ProviderRouter, RouteFailureKind};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use subagent_runner::{
    CancellationFlag, SubagentEvent, SubagentExecutor, SubagentManager, SubagentProfile,
    SubagentResult, SubagentStatus, SubagentTask,
};
use tokio::sync::{Notify, broadcast};
use zcode_browser::BrowserController;
use zcode_core::{
    Effort, MessageRole, Mode, ProjectStore, ProviderProfile, ProviderStore, Run, RunStatus, Store,
    TokenUsage, files,
};
use zcode_llm::{ChatMessage, LlmClient, LlmDelta, ToolDefinition};
use zcode_tools::{
    ToolContext, ToolExecution, all_tool_definitions,
    approval::{ApprovalGate, ApprovalMode, ApprovalRequest},
    capabilities_store::{CapabilitiesStore, HookEvent},
    diff_edit::{CheckpointStore, unified_diff},
    execute_tool,
    mcp_client::{McpConfig, McpManager, McpStore},
    remote_exec::RemoteExecutor,
};

pub mod agent_log;
mod completion;
mod continuous;
mod session;
mod system_prompt;
use session::{Continuation, digest, signature};
use tokio_util::sync::CancellationToken;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
const HOOK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    PhaseBoundary {
        run_id: u64,
        task_id: u64,
    },
    AttemptReset {
        run_id: u64,
        task_id: u64,
        text_bytes: usize,
        reasoning_bytes: usize,
    },
    RunStatus {
        run_id: u64,
        task_id: u64,
        status: RunStatus,
        detail: Option<String>,
    },
    TextDelta {
        run_id: u64,
        task_id: u64,
        delta: String,
    },
    ReasoningDelta {
        run_id: u64,
        task_id: u64,
        delta: String,
    },
    ToolStart {
        run_id: u64,
        task_id: u64,
        tool: String,
        call_id: String,
    },
    ToolResult {
        run_id: u64,
        task_id: u64,
        tool: String,
        call_id: String,
        ok: bool,
        preview: String,
    },
    Usage {
        run_id: u64,
        task_id: u64,
        usage: TokenUsage,
    },
    ApprovalRequired {
        run_id: u64,
        task_id: u64,
        request_id: String,
        tool: String,
        summary: String,
        preview_diff: Option<String>,
    },
    ApprovalResolved {
        run_id: u64,
        task_id: u64,
        request_id: String,
        allowed: bool,
    },
    ProviderFailover {
        run_id: u64,
        task_id: u64,
        from_provider: String,
        to_provider: String,
        model: String,
        reason: String,
    },
    HookResult {
        run_id: u64,
        task_id: u64,
        event: String,
        hook_id: String,
        blocked: bool,
        exit_code: i32,
        stderr: String,
    },
    CheckpointCreated {
        run_id: u64,
        task_id: u64,
        checkpoint_id: String,
        path: String,
    },
    Subagent {
        run_id: u64,
        task_id: u64,
        event: SubagentEvent,
    },
}

struct RuntimeSubagentExecutor {
    app_root: Arc<PathBuf>,
    state_dir: Arc<PathBuf>,
    providers: Arc<Mutex<ProviderStore>>,
    projects: Arc<Mutex<ProjectStore>>,
    store: Arc<Mutex<Store>>,
    browser: BrowserController,
    llm: LlmClient,
    router: ProviderRouter,
    windows: Arc<Mutex<HashMap<(String, String), u64>>>,
}

impl RuntimeSubagentExecutor {
    fn plan_candidates(&self, model_hint: &str) -> Vec<(ProviderProfile, String)> {
        let Ok(guard) = self.providers.lock() else {
            return Vec::new();
        };
        let Some((primary, model)) = guard.resolve_for_run("", model_hint) else {
            return Vec::new();
        };
        let reg = guard.registry();
        let enabled_ids: Vec<String> = reg
            .providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.id.clone())
            .collect();
        let priorities_map: HashMap<String, Vec<String>> = reg
            .model_priorities
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let planned =
            self.router
                .plan_candidates(&model, &primary.id, &priorities_map, &enabled_ids);
        let mut list = Vec::new();
        for cand in planned {
            if let Some(profile) = reg
                .providers
                .iter()
                .find(|p| p.enabled && p.id == cand.provider_id)
            {
                list.push((profile.clone(), cand.model));
            }
        }
        if list.is_empty() {
            list.push((primary, model));
        }
        list
    }

    fn context_window(&self, candidates: &[(ProviderProfile, String)]) -> u64 {
        let windows = self.windows.lock().ok();
        candidates
            .iter()
            .filter_map(|(p, m)| windows.as_ref()?.get(&(p.id.clone(), m.clone())).copied())
            .min()
            .unwrap_or(131072)
    }

    async fn call_llm_with_failover(
        &self,
        provider_candidates: &[(ProviderProfile, String)],
        chat: &[ChatMessage],
        tools: &[ToolDefinition],
        cancel: &CancellationFlag,
    ) -> Result<Option<zcode_llm::LlmResponse>, String> {
        let mut last_err = None;
        for (provider, model) in provider_candidates {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let candidates = self
                .providers
                .lock()
                .ok()
                .and_then(|g| {
                    g.registry()
                        .providers
                        .iter()
                        .find(|p| p.id == provider.id && p.enabled)
                        .map(ProviderProfile::candidate_keys)
                })
                .unwrap_or_default();
            let mut tried = std::collections::HashSet::new();
            let mut failed_kind = None;

            for (slot_id, api_key) in candidates {
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                if !tried.insert(api_key.trim().to_owned()) {
                    continue;
                }
                let mut attempt_provider = provider.clone();
                attempt_provider.api_key = api_key;
                let started = Instant::now();
                let req = self.llm.stream_chat(
                    &attempt_provider,
                    model,
                    chat,
                    tools,
                    Effort::Medium,
                    |_| {},
                );
                let resp = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(None),
                    r = req => r,
                };
                match resp {
                    Ok(r) => {
                        if let Some(sid) = slot_id
                            && let Ok(mut pg) = self.providers.lock()
                        {
                            pg.record_slot_result(
                                &provider.id,
                                &sid,
                                true,
                                200,
                                started.elapsed().as_millis() as u64,
                            );
                        }
                        self.router.record_success(&provider.id, model);
                        return Ok(Some(r));
                    }
                    Err(err) => {
                        let status = match &err {
                            zcode_llm::LlmError::Http(e) if e.is_timeout() => 408,
                            zcode_llm::LlmError::ApiStatus { status, .. } => *status,
                            _ => 0,
                        };
                        if let Some(sid) = slot_id
                            && let Ok(mut pg) = self.providers.lock()
                        {
                            pg.record_slot_result(
                                &provider.id,
                                &sid,
                                false,
                                status,
                                started.elapsed().as_millis() as u64,
                            );
                            if status == 429 || status == 408 {
                                let secs = match &err {
                                    zcode_llm::LlmError::ApiStatus {
                                        retry_after: Some(secs),
                                        ..
                                    } => *secs,
                                    _ => 45,
                                };
                                pg.cool_down(&provider.id, &attempt_provider.api_key, secs);
                            }
                        }
                        let msg = err.to_string();
                        let kind = ProviderRouter::classify_http_status(status, &msg);
                        failed_kind = Some(kind);
                        last_err = Some(msg);
                        if ProviderRouter::is_retryable(kind) {
                            continue;
                        }
                        break;
                    }
                }
            }

            if let Some(kind) = failed_kind {
                self.router.record_failure(&provider.id, model, kind);
            }
        }
        Err(last_err.unwrap_or_else(|| "All providers failed for subagent".into()))
    }
}

impl SubagentExecutor for RuntimeSubagentExecutor {
    fn execute(
        &self,
        task: SubagentTask,
        profile: SubagentProfile,
        cancel: CancellationFlag,
    ) -> Pin<Box<dyn Future<Output = SubagentResult> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            let model_hint = task
                .model_override
                .as_deref()
                .or(profile.model.as_deref())
                .unwrap_or("");

            let provider_candidates = self.plan_candidates(model_hint);
            if provider_candidates.is_empty() {
                return SubagentResult {
                    id: task.id,
                    role: task.role,
                    profile_name: profile.name,
                    status: SubagentStatus::Failed,
                    output: String::new(),
                    error: Some("No enabled LLM provider configured for subagent".into()),
                    steps_used: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    input_tokens: 0,
                    output_tokens: 0,
                };
            }
            let window = self.context_window(&provider_candidates);

            let project_id = self
                .store
                .lock()
                .ok()
                .and_then(|g| g.snapshot().task(task.task_id).map(|t| t.project.clone()))
                .unwrap_or_default();

            let workspace_root =
                resolve_workspace_root_from(&self.app_root, &self.projects, &project_id);
            let tool_mode = if profile
                .allowed_tools
                .iter()
                .all(|t| matches!(t.as_str(), "read_file" | "list_dir" | "grep_search"))
            {
                Mode::Plan
            } else {
                Mode::Code
            };
            let tool_ctx = ToolContext {
                workspace_root: workspace_root.clone(),
                state_dir: self.state_dir.as_ref().clone(),
                mode: tool_mode,
                browser: self.browser.clone(),
            };

            let mut tools: Vec<ToolDefinition> = all_tool_definitions()
                .into_iter()
                .filter(|t| profile.is_tool_allowed(&t.name))
                .collect();
            tools.push(completion::definition());
            let tools_tokens = continuous::estimate_tools_tokens(&tools);

            let mut chat = vec![
                ChatMessage::system(format!(
                    "{}\n{}\nWhen done, reply without tools or call finish_task alone.\nWorkspace directory: {}",
                    profile.system_prompt,
                    completion::SCOPE,
                    workspace_root.display()
                )),
                ChatMessage::user(task.prompt.clone()),
            ];

            let mut total_in = 0u64;
            let mut total_out = 0u64;
            let mut steps_used = 0usize;
            let max_steps = profile.max_steps.max(1);

            for _ in 0..max_steps {
                if cancel.is_cancelled() {
                    return SubagentResult {
                        id: task.id,
                        role: task.role,
                        profile_name: profile.name,
                        status: SubagentStatus::Cancelled,
                        output: String::new(),
                        error: Some("Cancelled".into()),
                        steps_used,
                        duration_ms: started.elapsed().as_millis() as u64,
                        input_tokens: total_in,
                        output_tokens: total_out,
                    };
                }
                continuous::compact_subagent_chat(&mut chat, tools_tokens, window);
                steps_used += 1;

                let mut resp = match self
                    .call_llm_with_failover(&provider_candidates, &chat, &tools, &cancel)
                    .await
                {
                    Ok(Some(r)) => r,
                    Ok(None) => {
                        return SubagentResult {
                            id: task.id,
                            role: task.role,
                            profile_name: profile.name,
                            status: SubagentStatus::Cancelled,
                            output: String::new(),
                            error: Some("Cancelled".into()),
                            steps_used,
                            duration_ms: started.elapsed().as_millis() as u64,
                            input_tokens: total_in,
                            output_tokens: total_out,
                        };
                    }
                    Err(err_msg) => {
                        return SubagentResult {
                            id: task.id,
                            role: task.role,
                            profile_name: profile.name,
                            status: SubagentStatus::Failed,
                            output: String::new(),
                            error: Some(err_msg),
                            steps_used,
                            duration_ms: started.elapsed().as_millis() as u64,
                            input_tokens: total_in,
                            output_tokens: total_out,
                        };
                    }
                };

                total_in = total_in.saturating_add(resp.usage.input_tokens);
                total_out = total_out.saturating_add(resp.usage.output_tokens);

                if let Ok(Some(summary)) = completion::take_summary(&mut resp.tool_calls) {
                    return SubagentResult {
                        id: task.id,
                        role: task.role,
                        profile_name: profile.name,
                        status: SubagentStatus::Completed,
                        output: summary,
                        error: None,
                        steps_used,
                        duration_ms: started.elapsed().as_millis() as u64,
                        input_tokens: total_in,
                        output_tokens: total_out,
                    };
                }

                if resp.tool_calls.is_empty() {
                    return SubagentResult {
                        id: task.id,
                        role: task.role,
                        profile_name: profile.name,
                        status: SubagentStatus::Completed,
                        output: resp.text,
                        error: None,
                        steps_used,
                        duration_ms: started.elapsed().as_millis() as u64,
                        input_tokens: total_in,
                        output_tokens: total_out,
                    };
                }

                chat.push(ChatMessage::assistant(resp.text, resp.tool_calls.clone()));
                // Run pure read-only batches concurrently for fast exploration; keep mutating calls sequential.
                let all_readonly = resp.tool_calls.len() > 1
                    && resp
                        .tool_calls
                        .iter()
                        .all(|tc| continuous::is_pure_readonly_local_tool(&tc.name));
                if all_readonly {
                    let mut set = tokio::task::JoinSet::new();
                    for (idx, tc) in resp.tool_calls.into_iter().enumerate() {
                        let ctx = tool_ctx.clone();
                        let allowed = profile.is_tool_allowed(&tc.name);
                        let prof_name = profile.name.clone();
                        set.spawn(async move {
                            let exec = if allowed {
                                execute_tool(&ctx, &tc.name, &tc.arguments).await
                            } else {
                                ToolExecution {
                                    ok: false,
                                    output: format!(
                                        "Tool '{}' is not permitted for subagent '{}'",
                                        tc.name, prof_name
                                    ),
                                }
                            };
                            (idx, tc, exec)
                        });
                    }
                    let mut results: Vec<Option<(zcode_llm::ToolCall, ToolExecution)>> =
                        vec![None; set.len()];
                    while let Some(joined) = set.join_next().await {
                        if let Ok((idx, tc, exec)) = joined
                            && idx < results.len()
                        {
                            results[idx] = Some((tc, exec));
                        }
                    }
                    for (tc, exec) in results.into_iter().flatten() {
                        let capped = continuous::compact_tool_output(
                            &exec.output,
                            continuous::SUBAGENT_TOOL_OUTPUT_MAX_CHARS,
                        );
                        chat.push(ChatMessage::tool_result(tc.id, tc.name, capped));
                    }
                } else {
                    for tc in resp.tool_calls {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let exec = if profile.is_tool_allowed(&tc.name) {
                            execute_tool(&tool_ctx, &tc.name, &tc.arguments).await
                        } else {
                            ToolExecution {
                                ok: false,
                                output: format!(
                                    "Tool '{}' is not permitted for subagent '{}'",
                                    tc.name, profile.name
                                ),
                            }
                        };
                        let capped = continuous::compact_tool_output(
                            &exec.output,
                            continuous::SUBAGENT_TOOL_OUTPUT_MAX_CHARS,
                        );
                        chat.push(ChatMessage::tool_result(tc.id, tc.name, capped));
                    }
                }
            }

            // Graceful wrap-up synthesis turn when step limit is reached so discovered work is not lost.
            if !cancel.is_cancelled() {
                chat.push(ChatMessage::user(
                    "Step limit reached. Do not call any more tools. Provide a concise final summary of everything you verified and any remaining gaps.",
                ));
                continuous::compact_subagent_chat(&mut chat, 0, window);
                if let Ok(Some(wrap)) = self
                    .call_llm_with_failover(&provider_candidates, &chat, &[], &cancel)
                    .await
                {
                    total_in = total_in.saturating_add(wrap.usage.input_tokens);
                    total_out = total_out.saturating_add(wrap.usage.output_tokens);
                    if !wrap.text.trim().is_empty() {
                        return SubagentResult {
                            id: task.id,
                            role: task.role,
                            profile_name: profile.name,
                            status: SubagentStatus::Completed,
                            output: wrap.text,
                            error: None,
                            steps_used,
                            duration_ms: started.elapsed().as_millis() as u64,
                            input_tokens: total_in,
                            output_tokens: total_out,
                        };
                    }
                }
            }

            SubagentResult {
                id: task.id,
                role: task.role,
                profile_name: profile.name,
                status: SubagentStatus::Failed,
                output: String::new(),
                error: Some(format!(
                    "Subagent reached max_steps ({})",
                    profile.max_steps
                )),
                steps_used,
                duration_ms: started.elapsed().as_millis() as u64,
                input_tokens: total_in,
                output_tokens: total_out,
            }
        })
    }
}

fn resolve_workspace_root_from(
    app_root: &PathBuf,
    projects: &Arc<Mutex<ProjectStore>>,
    project_id: &str,
) -> PathBuf {
    if let Ok(guard) = projects.lock()
        && let Some(custom) = guard.find(project_id)
    {
        return custom.root.clone();
    }
    if let Some(builtin) = files::project(project_id) {
        let candidate = app_root.join(builtin.root);
        if candidate.is_dir() {
            return candidate;
        }
    }
    app_root.clone()
}

#[derive(Clone)]
pub struct AgentRuntime {
    app_root: Arc<PathBuf>,
    state_dir: Arc<PathBuf>,
    store: Arc<Mutex<Store>>,
    providers: Arc<Mutex<ProviderStore>>,
    projects: Arc<Mutex<ProjectStore>>,
    browser: BrowserController,
    llm: LlmClient,
    notify: Arc<Notify>,
    events_tx: broadcast::Sender<StreamEvent>,
    cancels: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    windows: Arc<Mutex<HashMap<(String, String), u64>>>,
    worker_started: Arc<AtomicBool>,
    approval: ApprovalGate,
    router: ProviderRouter,
    checkpoints: CheckpointStore,
    mcp: Arc<McpManager>,
    subagents: Arc<SubagentManager>,
    remote_exec: RemoteExecutor,
    agent_log: Arc<agent_log::AgentLog>,
}

impl AgentRuntime {
    pub fn new(
        app_root: PathBuf,
        state_dir: PathBuf,
        store: Arc<Mutex<Store>>,
        providers: Arc<Mutex<ProviderStore>>,
        projects: Arc<Mutex<ProjectStore>>,
        browser: BrowserController,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        let app_root_arc = Arc::new(app_root);
        let state_dir_arc = Arc::new(state_dir);
        let llm = LlmClient::new();
        let router = ProviderRouter::default();
        let windows: Arc<Mutex<HashMap<(String, String), u64>>> = Default::default();

        let sub_exec = Arc::new(RuntimeSubagentExecutor {
            app_root: app_root_arc.clone(),
            state_dir: state_dir_arc.clone(),
            providers: providers.clone(),
            projects: projects.clone(),
            store: store.clone(),
            browser: browser.clone(),
            llm: llm.clone(),
            router: router.clone(),
            windows: windows.clone(),
        });

        Self {
            app_root: app_root_arc,
            state_dir: Arc::clone(&state_dir_arc),
            store,
            providers,
            projects,
            browser,
            llm,
            notify: Arc::new(Notify::new()),
            events_tx,
            windows,
            cancels: Arc::new(Mutex::new(HashMap::new())),
            worker_started: Arc::new(AtomicBool::new(false)),
            approval: ApprovalGate::new(ApprovalMode::Ask),
            router,
            checkpoints: CheckpointStore::new(),
            mcp: Arc::new(McpManager::new(McpConfig::default())),
            subagents: Arc::new(SubagentManager::new(4, sub_exec)),
            remote_exec: RemoteExecutor::new(),
            agent_log: Arc::new(agent_log::AgentLog::new(state_dir_arc.as_ref().clone())),
        }
    }

    pub fn llm(&self) -> &LlmClient {
        &self.llm
    }

    pub fn browser(&self) -> &BrowserController {
        &self.browser
    }

    pub fn approval(&self) -> &ApprovalGate {
        &self.approval
    }

    pub fn router(&self) -> &ProviderRouter {
        &self.router
    }

    pub fn checkpoints(&self) -> &CheckpointStore {
        &self.checkpoints
    }

    pub fn mcp(&self) -> &Arc<McpManager> {
        &self.mcp
    }

    pub fn subagents(&self) -> &Arc<SubagentManager> {
        &self.subagents
    }

    pub fn remote_exec(&self) -> &RemoteExecutor {
        &self.remote_exec
    }

    pub async fn reload_mcp_from_store(&self) -> Result<(), String> {
        let store = McpStore::default_user_store()?;
        let cfg = store.load().await?;
        self.mcp.reload_config(cfg).await;
        Ok(())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StreamEvent> {
        self.events_tx.subscribe()
    }

    pub fn wake_worker(&self) {
        self.notify.notify_one();
    }

    pub fn request_cancel(&self, run_id: u64) {
        if let Ok(guard) = self.cancels.lock()
            && let Some(flag) = guard.get(&run_id)
        {
            flag.cancel();
        }
        if let Ok(mut store) = self.store.try_lock()
            && let Some(r) = store
                .snapshot()
                .run(run_id)
                .filter(|r| matches!(r.status, RunStatus::Paused | RunStatus::Queued))
        {
            let tid = r.task_id;
            if store.update(|w| w.cancel_run(run_id)).is_ok() {
                self.emit(StreamEvent::RunStatus {
                    run_id,
                    task_id: tid,
                    status: RunStatus::Cancelled,
                    detail: None,
                });
            }
        }
        self.approval.cancel_run(run_id);
        self.subagents.cancel_parent_run(run_id);
        let _ = self.events_tx.send(StreamEvent::RunStatus {
            run_id,
            task_id: 0,
            status: RunStatus::Cancelled,
            detail: Some("Cancelled by user".into()),
        });
    }

    pub fn start_worker(&self) {
        if self.worker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let rt = self.clone();
        tokio::spawn(async move {
            let _ = rt.reload_mcp_from_store().await;
            rt.worker_loop().await;
        });
    }

    async fn worker_loop(self) {
        loop {
            let next_run = {
                let store = self.store.clone();
                tokio::task::spawn_blocking(move || {
                    let mut guard = store.lock().ok()?;
                    let snap = guard.snapshot();
                    if snap.ready_run().is_none() && snap.ready_followup().is_none() {
                        return None;
                    }
                    guard.update_with(|w| w.start_next_run()).ok().flatten()
                })
                .await
                .ok()
                .flatten()
            };

            match next_run {
                Some(run) => {
                    self.execute_run(run).await;
                }
                None => {
                    tokio::select! {
                        () = self.notify.notified() => {}
                        () = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }
    }

    fn resolve_workspace_root(&self, project_id: &str) -> PathBuf {
        resolve_workspace_root_from(&self.app_root, &self.projects, project_id)
    }

    fn emit(&self, ev: StreamEvent) {
        self.agent_log.record_stream_event(&ev);
        let _ = self.events_tx.send(ev);
    }

    fn resolve_provider_candidates(
        &self,
        provider_hint: &str,
        model_hint: &str,
    ) -> Result<(Vec<(ProviderProfile, String)>, String), String> {
        let guard = self
            .providers
            .lock()
            .map_err(|_| "Cannot lock provider store".to_string())?;
        let Some((primary, model)) = guard.resolve_for_run(provider_hint, model_hint) else {
            return Err(
                "Провайдер модели не настроен. Откройте Настройки → Провайдеры моделей, добавьте провайдера (URL, API-ключ и модель)."
                    .to_string(),
            );
        };
        let reg = guard.registry();
        let enabled_ids: Vec<String> = reg
            .providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.id.clone())
            .collect();
        let priorities_map: HashMap<String, Vec<String>> = reg
            .model_priorities
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let planned =
            self.router
                .plan_candidates(&model, &primary.id, &priorities_map, &enabled_ids);

        let mut list = Vec::new();
        for cand in planned {
            if let Some(profile) = reg
                .providers
                .iter()
                .find(|p| p.enabled && p.id == cand.provider_id)
            {
                list.push((profile.clone(), cand.model));
            }
        }
        if list.is_empty() {
            list.push((primary, model.clone()));
        }
        Ok((list, model))
    }

    async fn execute_run(&self, run: Run) {
        let cancel = CancellationToken::new();
        if let Ok(mut guard) = self.cancels.lock() {
            guard.insert(run.id, cancel.clone());
        }

        self.emit(StreamEvent::RunStatus {
            run_id: run.id,
            task_id: run.task_id,
            status: RunStatus::Running,
            detail: None,
        });

        let result = self.run_agent_loop(&run, &cancel).await;

        if let Ok(mut guard) = self.cancels.lock() {
            guard.remove(&run.id);
        }

        let cancelled = cancel.is_cancelled();
        if !cancelled
            && self
                .store
                .lock()
                .ok()
                .and_then(|g| g.snapshot().run(run.id).map(|r| r.status))
                != Some(RunStatus::Running)
        {
            return;
        }
        let store = self.store.clone();
        let run_id = run.id;
        let task_id = run.task_id;
        if cancelled {
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut g) = store.lock() {
                    let _ = g.update(|w| w.cancel_run(run_id));
                }
            })
            .await;
            self.emit(StreamEvent::RunStatus {
                run_id,
                task_id,
                status: RunStatus::Cancelled,
                detail: Some("Отменено пользователем".into()),
            });
        } else {
            match result {
                Ok(()) => {
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(mut g) = store.lock() {
                            let _ = g.update(|w| w.finish_run(run_id, true, None));
                        }
                    })
                    .await;
                    self.emit(StreamEvent::RunStatus {
                        run_id,
                        task_id,
                        status: RunStatus::Completed,
                        detail: None,
                    });
                }
                Err(err_msg) => {
                    let msg_clone = err_msg.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(mut g) = store.lock() {
                            let _ = g.update(|w| w.finish_run(run_id, false, Some(msg_clone)));
                        }
                    })
                    .await;
                    self.emit(StreamEvent::RunStatus {
                        run_id,
                        task_id,
                        status: RunStatus::Failed,
                        detail: Some(err_msg),
                    });
                }
            }
        }
    }

    async fn run_agent_loop(&self, run: &Run, cancel: &CancellationToken) -> Result<(), String> {
        let task = {
            let guard = self
                .store
                .lock()
                .map_err(|_| "Cannot lock workspace store".to_string())?;
            guard
                .snapshot()
                .task(run.task_id)
                .cloned()
                .ok_or_else(|| "Task not found".to_string())?
        };

        let trigger = task
            .messages
            .get(run.message_index)
            .or_else(|| task.messages.last())
            .ok_or_else(|| "Task has no messages".to_string())?;
        let mode = trigger.mode;
        let effort = trigger.effort;

        let (provider_candidates, initial_model) =
            self.resolve_provider_candidates(&trigger.provider, &trigger.model)?;

        let workspace_root = self.resolve_workspace_root(&task.project);
        let first_provider = provider_candidates
            .first()
            .map(|(p, _)| p.id.as_str())
            .unwrap_or(&trigger.provider);
        self.agent_log.record_run_start(
            run.id,
            task.id,
            first_provider,
            &initial_model,
            mode.label(),
            &workspace_root,
        );
        let caps = CapabilitiesStore::with_default_global(workspace_root.clone());
        let disabled_skills: std::collections::HashSet<String> =
            std::fs::read_to_string(self.state_dir.join("settings.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|v| {
                    v.get("disabledSkills").and_then(|a| a.as_array()).map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect()
                    })
                })
                .unwrap_or_default();
        let extra_ctx = caps
            .build_system_context_with_disabled(&trigger.text, true, &disabled_skills)
            .await;

        let tool_ctx = ToolContext {
            workspace_root: workspace_root.clone(),
            state_dir: self.state_dir.as_ref().clone(),
            mode,
            browser: self.browser.clone(),
        };

        let mut sys_prompt =
            system_prompt::build_agent_system_prompt(&self.state_dir, &workspace_root, mode);
        let session_ctx = system_prompt::build_session_context(&workspace_root).await;
        if !session_ctx.is_empty() {
            sys_prompt.push_str("\n\n");
            sys_prompt.push_str(&session_ctx);
        }
        if !extra_ctx.is_empty() {
            sys_prompt.push_str("\n\n");
            sys_prompt.push_str(&extra_ctx);
        }

        // Deferred MCP tool loading (`tool_search`): when >8 MCP tools are connected,
        // keep only their names in the prompt and load full JSONSchemas on demand to save 10–25K tokens/turn.
        const DEFERRED_MCP_THRESHOLD: usize = 8;
        let mut all_mcp_defs: Vec<ToolDefinition> = if mode != Mode::Question {
            self.mcp
                .list_tools()
                .await
                .into_iter()
                .filter(|mt| mt.name != completion::NAME)
                .map(|mt| ToolDefinition {
                    name: mt.name,
                    description: mt
                        .description
                        .unwrap_or_else(|| format!("MCP tool from {}", mt.server_name)),
                    parameters: mt.input_schema,
                })
                .collect()
        } else {
            Vec::new()
        };
        let use_deferred_mcp = all_mcp_defs.len() > DEFERRED_MCP_THRESHOLD;
        let mut deferred_mcp_map: std::collections::HashMap<String, ToolDefinition> =
            std::collections::HashMap::new();
        let mut loaded_mcp_tools: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        if use_deferred_mcp {
            let names: Vec<&str> = all_mcp_defs.iter().map(|t| t.name.as_str()).collect();
            sys_prompt.push_str("\n\n<deferred_mcp_tools>\n");
            sys_prompt.push_str(
                "Call `tool_search` (e.g. `select:tool_a,tool_b` or keywords) to load full schemas before calling any of these MCP tools:\n",
            );
            sys_prompt.push_str(&names.join(", "));
            sys_prompt.push_str("\n</deferred_mcp_tools>");
            for def in all_mcp_defs.drain(..) {
                deferred_mcp_map.insert(def.name.clone(), def);
            }
        }

        sys_prompt.push_str("\n\n");
        sys_prompt.push_str(completion::SCOPE);
        if mode != Mode::Question {
            sys_prompt.push_str("\nWhen done, reply without tools or call finish_task alone with your final answer. Never batch it with actions.");
        }
        let mut chat = vec![ChatMessage::system(sys_prompt)];

        for m in task.messages.iter().take(run.message_index + 1) {
            match m.role {
                MessageRole::User => {
                    let mut content = m.text.clone();
                    if !m.file.is_empty() {
                        content.push_str(&format!("\n[Attached file: {}]", m.file));
                    }
                    chat.push(ChatMessage::user(content));
                }
                MessageRole::Assistant => {
                    chat.push(ChatMessage::assistant(m.text.clone(), Vec::new()));
                }
                // Raw historical tool results lack their matching assistant call.
                MessageRole::Tool => continue,
            }
        }

        let mut tools = match mode {
            Mode::Question => Vec::new(),
            _ => all_tool_definitions(),
        };
        if mode != Mode::Question {
            tools.push(completion::definition());
            if use_deferred_mcp {
                tools.push(ToolDefinition {
                    name: "tool_search".into(),
                    description: "Load full JSONSchema definitions for deferred MCP tools listed in `<deferred_mcp_tools>`. Use `select:tool1,tool2` for exact names or keywords to search; batch all needed tools in one call.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Either `select:name1,name2` or space-separated keywords" },
                            "max_results": { "type": "integer", "minimum": 1, "maximum": 16, "default": 6 }
                        },
                        "required": ["query"]
                    }),
                });
            } else {
                tools.extend(all_mcp_defs);
            }
            tools.push(ToolDefinition {
                name: "invoke_subagents".into(),
                description: "Launch parallel subagents (profiles: 'general-purpose' or 'Explore'). Do quick 1–2 file lookups inline; spawn subagents for independent parallel work or broad codebase sweeps. Brief each subagent with goal, ruled-out paths, and target files; for reviews share the code without biasing with your conclusion; wait for results instead of duplicating their work.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "tasks": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "profile": { "type": "string", "description": "Subagent profile name ('general-purpose' or 'Explore')" },
                                    "role": { "type": "string" },
                                    "prompt": { "type": "string" },
                                    "model": { "type": "string", "description": "Optional model override for this subagent" },
                                    "timeout_secs": { "type": "integer", "default": 120 }
                                },
                                "required": ["prompt"]
                            }
                        }
                    },
                    "required": ["tasks"]
                }),
            });
        }

        let approval_mode = match mode {
            Mode::Ask => ApprovalMode::Ask,
            Mode::Plan => ApprovalMode::Plan,
            Mode::Code | Mode::Auto | Mode::Question => ApprovalMode::Auto,
        };

        let mut progress = run.progress.clone();
        let mut c = Continuation::restore(&mut progress)?;
        if c.completed {
            return Ok(());
        }
        let base = chat.clone();
        if !c.memory.is_empty() {
            chat.push(ChatMessage::user(c.memory.clone()));
        }
        chat.extend(c.history.clone());
        let budget = self.run_budget();
        let window = self.context_window(&provider_candidates);
        let mut tools_tokens = continuous::estimate_tools_tokens(&tools);
        let mut recent_sigs = std::collections::VecDeque::with_capacity(8);
        let mut total_usage = c.usage;
        let steps = zcode_tools::diff_edit::StepStore::new(
            &self.state_dir,
            &workspace_root,
            run.task_id,
            run.id,
        )?;
        let mut accumulated_reasoning = String::new();
        let mut used_provider_name = provider_candidates[0].0.name.clone();
        let mut used_model = initial_model.clone();

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }

            if c.pending.is_empty() {
                if budget > 0 && progress.spent.saturating_sub(progress.budget_mark) >= budget {
                    return self
                        .save_step(run, &mut progress, &c, Some("budget"), None)
                        .await;
                }
                if !progress.retry_step {
                    progress.step += 1;
                    progress.ordinal += 1;
                }
                progress.retry_step = true;
                if progress.phases.is_empty()
                    && let Ok(store) = self.store.lock()
                    && let Some(fresh) = store.snapshot().run(run.id)
                {
                    progress.phases.clone_from(&fresh.progress.phases);
                }
                if !c.phase_active
                    && let Some(phase) = progress.phases.iter().find(|f| !f.done)
                {
                    let instruction = ChatMessage::user(format!(
                        "Current approved phase: {}. Complete only this phase. When finished, respond with a short summary of results, decisions, changed paths and next steps. Never include secrets.",
                        phase.title
                    ));
                    chat.push(instruction.clone());
                    c.history.push(instruction);
                    c.phase_active = true;
                }
                let mut estimate =
                    self.prepare_context(&base, &mut chat, &mut c, tools_tokens, window, false);
                progress.context_tokens = Some(estimate);
                progress.estimated = true;
                self.save_step(run, &mut progress, &c, None, None).await?;
                let mut last_err: Option<String> = None;
                let mut turn_resp = None;
                let mut overflow_retried = false;

                'llm_attempt: loop {
                    let mut saw_overflow = false;
                    for (cand_idx, (provider, model)) in provider_candidates.iter().enumerate() {
                        if cancel.is_cancelled() {
                            return Ok(());
                        }
                        let candidates = self
                            .providers
                            .lock()
                            .ok()
                            .and_then(|g| {
                                g.registry()
                                    .providers
                                    .iter()
                                    .find(|p| p.id == provider.id && p.enabled)
                                    .map(ProviderProfile::candidate_keys)
                            })
                            .unwrap_or_default();
                        let mut tried = std::collections::HashSet::new();
                        let mut provider_failed_kind = None;
                        let mut client_request_error: Option<String> = None;
                        let total_keys = candidates.len();

                        for (slot_idx, (slot_id, api_key)) in candidates.into_iter().enumerate() {
                            if cancel.is_cancelled() {
                                return Ok(());
                            }
                            if !tried.insert(api_key.trim().to_owned()) {
                                continue;
                            }
                            let Some(mut attempt_provider) = self.providers.lock().ok().and_then(|g| {
                                g.registry()
                                    .providers
                                    .iter()
                                    .find(|p| {
                                        p.id == provider.id
                                            && p.enabled
                                            && p.candidate_keys()
                                                .iter()
                                                .any(|(id, k)| id == &slot_id && k == &api_key)
                                    })
                                    .cloned()
                            }) else {
                                continue;
                            };
                            attempt_provider.api_key = api_key;

                            // Retry transient RPM 429 / 502 / 503 / 504 with short backoff on the same key
                            // before cooling it down or rotating away.
                            let mut transient_retry = 0u8;
                            let mut slot_done = false;
                            while !slot_done {
                                if cancel.is_cancelled() {
                                    return Ok(());
                                }
                                let tx = self.events_tx.clone();
                                let run_id = run.id;
                                let task_id = run.task_id;
                                let started = Instant::now();
                                let mut text_bytes = 0;
                                let mut reasoning_bytes = 0;
                                let request = self.llm.stream_chat(
                                    &attempt_provider,
                                    model,
                                    &chat,
                                    &tools,
                                    effort,
                                    |delta| match delta {
                                        LlmDelta::Text(s) => {
                                            text_bytes += s.len();
                                            let _ = tx.send(StreamEvent::TextDelta {
                                                run_id,
                                                task_id,
                                                delta: s,
                                            });
                                        }
                                        LlmDelta::Reasoning(s) => {
                                            reasoning_bytes += s.len();
                                            let _ = tx.send(StreamEvent::ReasoningDelta {
                                                run_id,
                                                task_id,
                                                delta: s,
                                            });
                                        }
                                        LlmDelta::ToolCallStart { .. } | LlmDelta::Usage(_) => {}
                                    },
                                );
                                let response = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => return Ok(()),
                                    result = request => result,
                                };
                                match response {
                                    Ok(r) => {
                                        if let Some(sid) = slot_id.as_ref()
                                            && let Ok(mut pg) = self.providers.lock()
                                        {
                                            pg.record_slot_result(
                                                &provider.id,
                                                sid,
                                                true,
                                                200,
                                                started.elapsed().as_millis() as u64,
                                            );
                                        }
                                        self.router.record_success(&provider.id, model);
                                        used_provider_name = provider.name.clone();
                                        used_model = model.clone();
                                        turn_resp = Some(r);
                                        break;
                                    }
                                    Err(err) => {
                                        if text_bytes + reasoning_bytes > 0 {
                                            self.emit(StreamEvent::AttemptReset {
                                                run_id,
                                                task_id,
                                                text_bytes,
                                                reasoning_bytes,
                                            });
                                        }
                                        let status = match &err {
                                            zcode_llm::LlmError::Http(e) if e.is_timeout() => 408,
                                            zcode_llm::LlmError::ApiStatus { status, .. } => *status,
                                            _ => 0,
                                        };
                                        let msg = err.to_string();
                                        let short_msg: String = msg.chars().take(280).collect();
                                        if continuous::is_context_overflow_error(status, &msg) {
                                            saw_overflow = true;
                                            last_err = Some("Превышен контекст модели — автосжатие".into());
                                            break;
                                        }

                                        // HTTP 400 / 422 are request/payload format errors (e.g. tool_call_id or
                                        // reasoning_content mismatch), NOT bad or exhausted API keys.
                                        if matches!(status, 400 | 422) {
                                            let detail = format!("HTTP {status}: {short_msg}");
                                            client_request_error = Some(detail.clone());
                                            last_err = Some(detail);
                                            break;
                                        }

                                        let msg_lc = msg.to_ascii_lowercase();
                                        let is_quota_exhausted = msg_lc.contains("insufficient_quota")
                                            || msg_lc.contains("insufficient_balance")
                                            || msg_lc.contains("quota exceeded")
                                            || msg_lc.contains("billing");
                                        let is_transient_rpm_or_gateway = (status == 429 && !is_quota_exhausted)
                                            || matches!(status, 502 | 503 | 504);

                                        let is_last_key_slot = slot_idx + 1 >= total_keys;
                                        if is_transient_rpm_or_gateway
                                            && is_last_key_slot
                                            && transient_retry < 2
                                        {
                                            let delay_secs = match &err {
                                                zcode_llm::LlmError::ApiStatus {
                                                    retry_after: Some(secs),
                                                    ..
                                                } if *secs <= 8 => (*secs).max(1),
                                                _ => 2u64 << transient_retry, // 2s -> 4s
                                            };
                                            transient_retry += 1;
                                            tokio::select! {
                                                biased;
                                                _ = cancel.cancelled() => return Ok(()),
                                                _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
                                            }
                                            continue;
                                        }

                                        if let Some(sid) = slot_id.as_ref()
                                            && let Ok(mut pg) = self.providers.lock()
                                        {
                                            pg.record_slot_result(
                                                &provider.id,
                                                sid,
                                                false,
                                                status,
                                                started.elapsed().as_millis() as u64,
                                            );
                                            if status == 429 || status == 408 {
                                                let secs = match &err {
                                                    zcode_llm::LlmError::ApiStatus {
                                                        retry_after: Some(secs),
                                                        ..
                                                    } => *secs,
                                                    _ => 45,
                                                };
                                                pg.cool_down(&provider.id, &attempt_provider.api_key, secs);
                                            }
                                        }
                                        let kind = ProviderRouter::classify_http_status(status, &msg);
                                        provider_failed_kind = Some(kind);
                                        last_err = Some(if status > 0 {
                                            format!("HTTP {status}: {short_msg}")
                                        } else {
                                            short_msg
                                        });
                                        slot_done = true;
                                        if !ProviderRouter::is_retryable(kind) {
                                            break;
                                        }
                                    }
                                }
                            }
                            if turn_resp.is_some()
                                || saw_overflow
                                || client_request_error.is_some()
                                || provider_failed_kind
                                    .is_some_and(|k| !ProviderRouter::is_retryable(k))
                            {
                                break;
                            }
                        }

                        if turn_resp.is_some() || saw_overflow {
                            break;
                        }
                        if client_request_error.is_some() {
                            break;
                        }

                        if let Some(kind) = provider_failed_kind {
                            self.router.record_failure(&provider.id, model, kind);
                            if ProviderRouter::is_retryable(kind)
                                && let Some((next_prov, _)) = provider_candidates.get(cand_idx + 1)
                            {
                                self.emit(StreamEvent::ProviderFailover {
                                    run_id: run.id,
                                    task_id: run.task_id,
                                    from_provider: provider.name.clone(),
                                    to_provider: next_prov.name.clone(),
                                    model: model.clone(),
                                    reason: last_err.clone().unwrap_or_else(|| format!("{kind:?}")),
                                });
                            } else if kind == RouteFailureKind::Cancelled {
                                return Ok(());
                            }
                        }
                    }

                    if turn_resp.is_none() && saw_overflow && !overflow_retried {
                        overflow_retried = true;
                        let smaller = self.prepare_context(
                            &base,
                            &mut chat,
                            &mut c,
                            tools_tokens,
                            window.saturating_mul(2) / 3,
                            true,
                        );
                        if smaller < estimate {
                            estimate = smaller;
                            progress.context_tokens = Some(estimate);
                            progress.estimated = true;
                            continue 'llm_attempt;
                        }
                    }
                    break 'llm_attempt;
                }

                let mut resp = match turn_resp {
                    Some(r) => r,
                    None => {
                        let detail = last_err.as_deref().unwrap_or("exhausted");
                        return self
                            .save_step(run, &mut progress, &c, Some(detail), None)
                            .await;
                    }
                };

                if cancel.is_cancelled() {
                    return Ok(());
                }
                let input = resp.usage.input_tokens;
                let output = resp.usage.output_tokens;
                c.previous_prompt = (input > 0).then_some((input, estimate));
                let cost_in = if input > 0 { input } else { estimate };
                let cost_out = if output > 0 {
                    output
                } else {
                    (resp.text.len()
                        + resp.reasoning.len()
                        + serde_json::to_vec(&resp.tool_calls)
                            .unwrap_or_default()
                            .len())
                    .div_ceil(4) as u64
                };
                progress.spent = progress
                    .spent
                    .saturating_add(cost_in)
                    .saturating_add(cost_out);
                total_usage.input_tokens = total_usage
                    .input_tokens
                    .saturating_add(resp.usage.input_tokens);
                total_usage.output_tokens = total_usage
                    .output_tokens
                    .saturating_add(resp.usage.output_tokens);
                progress.retry_step = false;
                c.usage = total_usage;
                if resp.usage.input_tokens > 0 {
                    progress.context_tokens = Some(resp.usage.input_tokens);
                    progress.estimated = false;
                }
                self.emit(StreamEvent::Usage {
                    run_id: run.id,
                    task_id: run.task_id,
                    usage: resp.usage,
                });
                if !resp.reasoning.is_empty() {
                    if !accumulated_reasoning.is_empty() {
                        accumulated_reasoning.push('\n');
                    }
                    accumulated_reasoning.push_str(&resp.reasoning);
                }

                match completion::take_summary(&mut resp.tool_calls) {
                    Ok(Some(summary)) => {
                        if resp.text.is_empty() {
                            self.emit(StreamEvent::TextDelta {
                                run_id: run.id,
                                task_id: run.task_id,
                                delta: summary.clone(),
                            });
                        }
                        resp.text = summary;
                    }
                    Ok(None) => {}
                    Err(()) => {
                        progress.retry_step = true;
                        return self
                            .save_step(run, &mut progress, &c, Some("exhausted"), None)
                            .await;
                    }
                }
                if resp.tool_calls.is_empty() {
                    if c.phase_active
                        && let Some(index) = progress.phases.iter().position(|f| !f.done)
                    {
                        if resp.text.trim().is_empty() {
                            progress.retry_step = true;
                            return self
                                .save_step(run, &mut progress, &c, Some("exhausted"), None)
                                .await;
                        }
                        let summary = self.phase_summary(&resp.text);
                        let phase = &mut progress.phases[index];
                        phase.summary = Some(summary);
                        phase.done = true;
                        if self.save_phase_memory(run, index, phase).await.is_err() {
                            phase.done = false;
                            phase.summary = None;
                            progress.retry_step = true;
                            return self
                                .save_step(run, &mut progress, &c, Some("checkpoint"), None)
                                .await;
                        }
                        c.phase_active = false;
                        if index + 1 < progress.phases.len() {
                            accumulated_reasoning.clear();
                            progress.step = 0;
                            c.memory.clear();
                            c.previous_prompt = None;
                            progress.last_tool = None;
                            progress.last_stderr = None;
                            recent_sigs.clear();
                            c.history.clear();
                            let summaries: Vec<_> =
                                progress.phases.iter().filter(|f| f.done).collect();
                            c.history.push(ChatMessage::user(format!(
                                "Completed approved phases (context only): {}",
                                json!(summaries)
                            )));
                            c.history
                                .extend(c.hints.iter().cloned().map(ChatMessage::user));
                            chat = base.clone();
                            chat.extend(c.history.clone());
                            self.save_step(run, &mut progress, &c, None, None).await?;
                            self.emit(StreamEvent::PhaseBoundary {
                                run_id: run.id,
                                task_id: run.task_id,
                            });
                            continue;
                        }
                    }
                    let final_progress = progress.clone();
                    let rid = run.id;
                    let store = self.store.clone();
                    let tid = run.task_id;
                    let prov_name = used_provider_name.clone();
                    let mdl = used_model.clone();
                    let final_text = if resp.text.trim().is_empty() {
                        "(Пустой ответ от модели)".into()
                    } else {
                        resp.text
                    };
                    let reasoning = if accumulated_reasoning.is_empty() {
                        None
                    } else {
                        Some(accumulated_reasoning)
                    };
                    let usage_opt = if total_usage.input_tokens > 0 || total_usage.output_tokens > 0
                    {
                        Some(total_usage)
                    } else {
                        None
                    };
                    tokio::task::spawn_blocking(move || {
                    let mut guard = store
                        .lock()
                        .map_err(|_| "Cannot lock workspace store".to_string())?;
                    guard
                        .update(|w| {
                            let r=w.runs.iter_mut().find(|r|r.id==rid).ok_or(zcode_core::Failure::Missing)?;
                            if final_progress.phases.is_empty()&&!r.progress.phases.is_empty(){
                                w.plans.insert(tid,r.progress.phases.clone());
                            }
                            r.progress=final_progress;
                            r.progress.revision+=1;
                            r.progress.continuation=json!({"history":[],"pending":[],"hints":[],"usage":total_usage,"phase_active":false,"completed":true});
                            w.append_assistant_message(
                                tid, prov_name, mdl, final_text, reasoning, usage_opt,
                            )
                        })
                        .map_err(|e| format!("Failed to save assistant reply: {e:?}"))
                })
                .await
                .map_err(|e| e.to_string())??;

                    let stop_payload = json!({
                        "run_id": run.id,
                        "task_id": run.task_id,
                        "status": "completed",
                    });
                    let stop_hooks = caps
                        .run_hooks(
                            HookEvent::Stop,
                            None,
                            &stop_payload,
                            &workspace_root,
                            HOOK_TIMEOUT,
                        )
                        .await;
                    for hr in stop_hooks {
                        self.emit(StreamEvent::HookResult {
                            run_id: run.id,
                            task_id: run.task_id,
                            event: hr.event.as_str().into(),
                            hook_id: hr.hook_id,
                            blocked: hr.blocked,
                            exit_code: hr.exit_code,
                            stderr: hr.stderr,
                        });
                    }
                    return Ok(());
                }

                let msg = ChatMessage::assistant(resp.text, resp.tool_calls.clone());
                chat.push(msg.clone());
                c.history.push(msg);
                c.pending = resp.tool_calls.into();
                self.save_step(run, &mut progress, &c, None, None).await?;
            }

            while let Some(tc) = c.pending.front().cloned() {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                // Fast-path: execute consecutive pure read-only local tools concurrently in one
                // batch and persist with a single `save_step_tools` write instead of 2*N fsyncs.
                let ro_batch_len = c
                    .pending
                    .iter()
                    .take_while(|call| continuous::is_pure_readonly_local_tool(&call.name))
                    .count();
                if ro_batch_len >= 2 {
                    let mut batch_items = Vec::with_capacity(ro_batch_len);
                    let mut batch_loop = false;
                    let mut sim_last = progress.last_tool;
                    let mut sim_streak = progress.tool_streak;
                    let mut sim_allow = progress.allow_once;
                    for call in c.pending.iter().take(ro_batch_len) {
                        let parsed: Value =
                            serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                        let key = signature(&call.name, &parsed);
                        if sim_last == Some(key) && sim_streak >= 2 && !sim_allow {
                            batch_loop = true;
                            break;
                        }
                        sim_allow = false;
                        sim_streak = if sim_last == Some(key) {
                            sim_streak.saturating_add(1)
                        } else {
                            1
                        };
                        sim_last = Some(key);
                        batch_items.push((call.clone(), parsed, key));
                    }
                    if !batch_loop {
                        progress.allow_once = false;
                        let mut runnable = Vec::with_capacity(batch_items.len());
                        for (idx, (call, parsed, key)) in batch_items.into_iter().enumerate() {
                            self.emit(StreamEvent::ToolStart {
                                run_id: run.id,
                                task_id: run.task_id,
                                tool: call.name.clone(),
                                call_id: call.id.clone(),
                            });
                            let pre_payload = json!({
                                "run_id": run.id,
                                "task_id": run.task_id,
                                "tool": call.name,
                                "arguments": parsed,
                            });
                            let pre_results = caps
                                .run_hooks(
                                    HookEvent::PreToolUse,
                                    Some(&call.name),
                                    &pre_payload,
                                    &workspace_root,
                                    HOOK_TIMEOUT,
                                )
                                .await;
                            let mut blocked_msg: Option<String> = None;
                            for hr in pre_results {
                                let is_blk = hr.blocked;
                                let err_txt = hr.stderr.clone();
                                self.emit(StreamEvent::HookResult {
                                    run_id: run.id,
                                    task_id: run.task_id,
                                    event: hr.event.as_str().into(),
                                    hook_id: hr.hook_id.clone(),
                                    blocked: is_blk,
                                    exit_code: hr.exit_code,
                                    stderr: err_txt.clone(),
                                });
                                if is_blk {
                                    blocked_msg = Some(format!(
                                        "Blocked by PreToolUse hook '{}': {}",
                                        hr.hook_id,
                                        err_txt.trim()
                                    ));
                                }
                            }
                            runnable.push((idx, call, key, blocked_msg));
                        }

                        let mut set = tokio::task::JoinSet::new();
                        let count = runnable.len();
                        for (idx, call, key, blocked_msg) in runnable {
                            let ctx = tool_ctx.clone();
                            set.spawn(async move {
                                let exec = if let Some(msg) = blocked_msg {
                                    ToolExecution {
                                        ok: false,
                                        output: msg,
                                    }
                                } else {
                                    execute_tool(&ctx, &call.name, &call.arguments).await
                                };
                                (idx, call, key, exec)
                            });
                        }
                        let mut ordered: Vec<Option<(zcode_llm::ToolCall, u64, ToolExecution)>> =
                            vec![None; count];
                        while let Some(joined) = set.join_next().await {
                            if let Ok((idx, call, key, exec)) = joined
                                && idx < ordered.len()
                            {
                                ordered[idx] = Some((call, key, exec));
                            }
                        }

                        let mut records = Vec::with_capacity(count);
                        let mut oscillated = false;
                        for (call, key, exec) in ordered.into_iter().flatten() {
                            let post_payload = json!({
                                "run_id": run.id,
                                "task_id": run.task_id,
                                "tool": call.name,
                                "ok": exec.ok,
                                "output_preview": exec.output.chars().take(512).collect::<String>(),
                            });
                            let _ = caps
                                .run_hooks(
                                    HookEvent::PostToolUse,
                                    Some(&call.name),
                                    &post_payload,
                                    &workspace_root,
                                    HOOK_TIMEOUT,
                                )
                                .await;
                            let preview: String = exec.output.chars().take(400).collect();
                            self.emit(StreamEvent::ToolResult {
                                run_id: run.id,
                                task_id: run.task_id,
                                tool: call.name.clone(),
                                call_id: call.id.clone(),
                                ok: exec.ok,
                                preview,
                            });
                            let live_out = continuous::compact_tool_output(
                                &exec.output,
                                continuous::LIVE_TOOL_OUTPUT_MAX_CHARS,
                            );
                            let saved_out = continuous::compact_tool_output(
                                &exec.output,
                                continuous::SAVED_TOOL_OUTPUT_MAX_CHARS,
                            );
                            records.push((call.name.clone(), call.id.clone(), saved_out.clone()));
                            c.history.push(ChatMessage::tool_result(
                                call.id.clone(),
                                call.name.clone(),
                                saved_out,
                            ));
                            chat.push(ChatMessage::tool_result(call.id, call.name, live_out));
                            c.pending.pop_front();
                            continuous::record(&mut progress, key, None);
                            if continuous::record_oscillation(&mut recent_sigs, key) {
                                oscillated = true;
                            }
                        }
                        progress.in_flight = false;
                        let why = oscillated.then_some("loop");
                        self.save_step_tools(run, &mut progress, &c, why, records)
                            .await?;
                        if why.is_some() {
                            return Ok(());
                        }
                        continue;
                    }
                }

                let parsed_args: Value =
                    serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
                let key = signature(&tc.name, &parsed_args);
                if progress.last_tool == Some(key)
                    && progress.tool_streak >= 2
                    && !progress.allow_once
                {
                    return self
                        .save_step(run, &mut progress, &c, Some("loop"), None)
                        .await;
                }
                progress.allow_once = false;
                let is_readonly_local = continuous::is_pure_readonly_local_tool(&tc.name);
                if !is_readonly_local {
                    progress.in_flight = true;
                    self.save_step(run, &mut progress, &c, None, None).await?;
                }
                self.emit(StreamEvent::ToolStart {
                    run_id: run.id,
                    task_id: run.task_id,
                    tool: tc.name.clone(),
                    call_id: tc.id.clone(),
                });
                let mut stderr = None;
                let mut changed = None;

                // 1. PreToolUse Hooks
                let pre_payload = json!({
                    "run_id": run.id,
                    "task_id": run.task_id,
                    "tool": tc.name,
                    "arguments": parsed_args,
                });
                let pre_results = caps
                    .run_hooks(
                        HookEvent::PreToolUse,
                        Some(&tc.name),
                        &pre_payload,
                        &workspace_root,
                        HOOK_TIMEOUT,
                    )
                    .await;
                let mut blocked_msg: Option<String> = None;
                for hr in pre_results {
                    let is_blk = hr.blocked;
                    let err_txt = hr.stderr.clone();
                    self.emit(StreamEvent::HookResult {
                        run_id: run.id,
                        task_id: run.task_id,
                        event: hr.event.as_str().into(),
                        hook_id: hr.hook_id.clone(),
                        blocked: is_blk,
                        exit_code: hr.exit_code,
                        stderr: err_txt.clone(),
                    });
                    if is_blk {
                        blocked_msg = Some(format!(
                            "Blocked by PreToolUse hook '{}': {}",
                            hr.hook_id,
                            err_txt.trim()
                        ));
                    }
                }

                let exec = if let Some(msg) = blocked_msg {
                    ToolExecution {
                        ok: false,
                        output: msg,
                    }
                } else {
                    // 2. ApprovalGate for Ask / Plan modes
                    let preview_diff =
                        compute_preview_diff(&workspace_root, &tc.name, &parsed_args);
                    let req_id = format!("apr-{}-{}", run.id, tc.id);
                    let summary = format!("{} {}", tc.name, summarize_tool_args(&parsed_args));
                    let need_emit = approval_mode == ApprovalMode::Ask
                        && ApprovalGate::is_mutating_tool(&tc.name)
                        && !self.approval.is_tool_session_approved(&tc.name);
                    if need_emit {
                        self.emit(StreamEvent::ApprovalRequired {
                            run_id: run.id,
                            task_id: run.task_id,
                            request_id: req_id.clone(),
                            tool: tc.name.clone(),
                            summary: summary.clone(),
                            preview_diff: preview_diff.clone(),
                        });
                    }
                    let decision = self
                        .approval
                        .request_with_mode(
                            approval_mode,
                            ApprovalRequest {
                                id: req_id.clone(),
                                run_id: run.id,
                                task_id: run.task_id,
                                tool_name: tc.name.clone(),
                                summary,
                                preview_diff,
                            },
                            APPROVAL_TIMEOUT,
                        )
                        .await;
                    if need_emit {
                        self.emit(StreamEvent::ApprovalResolved {
                            run_id: run.id,
                            task_id: run.task_id,
                            request_id: req_id,
                            allowed: decision.is_allowed(),
                        });
                    }

                    if !decision.is_allowed() {
                        let reason = match decision {
                            zcode_tools::approval::ApprovalDecision::Deny(Some(r)) => r,
                            _ => "Denied by user".into(),
                        };
                        ToolExecution {
                            ok: false,
                            output: format!("Tool '{}' cancelled: {reason}", tc.name),
                        }
                    } else {
                        if cancel.is_cancelled() {
                            return Ok(());
                        }
                        let step = progress.ordinal;
                        let checkpoint = if matches!(tc.name.as_str(), "write_file" | "edit_file") {
                            if let Some(rel) = parsed_args["path"].as_str() {
                                let path = PathBuf::from(rel.trim());
                                let steps_clone = steps.clone();
                                let path_clone = path.clone();
                                let result = tokio::task::spawn_blocking(move || {
                                    steps_clone.before(step, &path_clone)
                                })
                                .await
                                .map_err(|e| e.to_string())
                                .and_then(|r| r);
                                changed = Some(path);
                                result
                            } else {
                                Ok(())
                            }
                        } else if tc.name.starts_with("mcp__")
                            || matches!(
                                tc.name.as_str(),
                                "run_command" | "invoke_subagents" | "browser_eval"
                            )
                        {
                            let steps_clone = steps.clone();
                            tokio::task::spawn_blocking(move || steps_clone.mark_partial(step))
                                .await
                                .map_err(|e| e.to_string())
                                .and_then(|r| r)
                        } else {
                            Ok(())
                        };
                        let mut checkpoint_tool_err: Option<ToolExecution> = None;
                        if let Err(ref cp_err) = checkpoint {
                            let is_path_error = cp_err.contains("Outside workspace")
                                || cp_err.contains("Protected checkpoint path")
                                || cp_err.contains("Invalid checkpoint path")
                                || cp_err.contains("Empty checkpoint path")
                                || cp_err.contains("Unsupported snapshot file")
                                || cp_err.contains("Checkpoint cannot follow links")
                                || cp_err.contains("escapes workspace");
                            if is_path_error {
                                changed = None;
                                checkpoint_tool_err = Some(ToolExecution {
                                    ok: false,
                                    output: format!(
                                        "Cannot modify file before snapshot: {cp_err}"
                                    ),
                                });
                            } else {
                                progress.in_flight = false;
                                self.emit(StreamEvent::ToolResult {
                                    run_id: run.id,
                                    task_id: run.task_id,
                                    tool: tc.name.clone(),
                                    call_id: tc.id.clone(),
                                    ok: false,
                                    preview: format!("Не удалось создать снимок: {cp_err}"),
                                });
                                return self
                                    .save_step(run, &mut progress, &c, Some("checkpoint"), None)
                                    .await;
                            }
                        }

                        // 4. Route MCP / ToolSearch / Subagents / Local Built-in tools
                        if let Some(err_exec) = checkpoint_tool_err {
                            err_exec
                        } else if tc.name == "tool_search" {
                            let query = parsed_args
                                .get("query")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .trim();
                            let max_results = parsed_args
                                .get("max_results")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(6)
                                .clamp(1, 16) as usize;
                            let mut matched: Vec<ToolDefinition> = Vec::new();
                            if let Some(rest) = query.strip_prefix("select:") {
                                for raw_name in rest.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                                    if let Some(def) = deferred_mcp_map.get(raw_name) {
                                        matched.push(def.clone());
                                    }
                                }
                            } else {
                                let terms: Vec<String> = query
                                    .split_whitespace()
                                    .map(|s| s.to_ascii_lowercase())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                let mut scored: Vec<(usize, &ToolDefinition)> = deferred_mcp_map
                                    .values()
                                    .filter_map(|def| {
                                        let hay = format!(
                                            "{} {}",
                                            def.name.to_ascii_lowercase(),
                                            def.description.to_ascii_lowercase()
                                        );
                                        let score = if terms.is_empty() {
                                            1
                                        } else {
                                            terms.iter().filter(|t| hay.contains(t.as_str())).count()
                                        };
                                        (score > 0).then_some((score, def))
                                    })
                                    .collect();
                                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
                                matched.extend(
                                    scored.into_iter().take(max_results).map(|(_, d)| d.clone()),
                                );
                            }
                            let mut out_lines = Vec::new();
                            for def in &matched {
                                if loaded_mcp_tools.insert(def.name.clone()) {
                                    tools.push(def.clone());
                                }
                                let encoded = json!({
                                    "name": def.name,
                                    "description": def.description,
                                    "parameters": def.parameters,
                                });
                                out_lines.push(format!("<function>{encoded}</function>"));
                            }
                            tools_tokens = continuous::estimate_tools_tokens(&tools);
                            if out_lines.is_empty() {
                                ToolExecution {
                                    ok: true,
                                    output: format!(
                                        "No deferred MCP tools matched '{query}'. Available: {}",
                                        deferred_mcp_map
                                            .keys()
                                            .cloned()
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    ),
                                }
                            } else {
                                ToolExecution {
                                    ok: true,
                                    output: format!(
                                        "Loaded {} MCP tool(s) into this session:\n<functions>\n{}\n</functions>",
                                        out_lines.len(),
                                        out_lines.join("\n")
                                    ),
                                }
                            }
                        } else if tc.name.starts_with("mcp__") {
                            match self.mcp.call_tool(&tc.name, parsed_args.clone()).await {
                                Ok(res) => {
                                    let text = res
                                        .content
                                        .iter()
                                        .filter_map(|b| b.text.as_deref())
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    ToolExecution {
                                        ok: !res.is_error,
                                        output: if text.is_empty() {
                                            res.raw.to_string()
                                        } else {
                                            text
                                        },
                                    }
                                }
                                Err(e) => ToolExecution {
                                    ok: false,
                                    output: e,
                                },
                            }
                        } else if tc.name == "invoke_subagents" {
                            let arr = parsed_args
                                .get("tasks")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let tasks: Vec<SubagentTask> = arr
                                .into_iter()
                                .enumerate()
                                .filter_map(|(i, item)| {
                                    let prompt = item.get("prompt")?.as_str()?.to_string();
                                    let profile_name = item
                                        .get("profile")
                                        .and_then(Value::as_str)
                                        .unwrap_or("general-purpose")
                                        .to_string();
                                    let role = item
                                        .get("role")
                                        .and_then(Value::as_str)
                                        .unwrap_or(&profile_name)
                                        .to_string();
                                    let model_override = item
                                        .get("model")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned);
                                    let secs = item
                                        .get("timeout_secs")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(120)
                                        .clamp(5, 600);
                                    Some(SubagentTask {
                                        id: format!("sub-{}-{}", run.id, i + 1),
                                        profile_name,
                                        role,
                                        prompt,
                                        model_override,
                                        parent_run_id: run.id,
                                        task_id: run.task_id,
                                        timeout: Duration::from_secs(secs),
                                    })
                                })
                                .collect();
                            let tx = self.events_tx.clone();
                            let rid = run.id;
                            let tid = run.task_id;
                            let cb: Arc<dyn Fn(SubagentEvent) + Send + Sync> =
                                Arc::new(move |ev| {
                                    let _ = tx.send(StreamEvent::Subagent {
                                        run_id: rid,
                                        task_id: tid,
                                        event: ev,
                                    });
                                });
                            let results = self.subagents.spawn_batch(tasks, Some(cb)).await;
                            // Account subagent token spend in parent budget & usage metrics.
                            let sub_in: u64 = results.iter().map(|r| r.input_tokens).sum();
                            let sub_out: u64 = results.iter().map(|r| r.output_tokens).sum();
                            if sub_in > 0 || sub_out > 0 {
                                progress.spent = progress
                                    .spent
                                    .saturating_add(sub_in)
                                    .saturating_add(sub_out);
                                total_usage.input_tokens =
                                    total_usage.input_tokens.saturating_add(sub_in);
                                total_usage.output_tokens =
                                    total_usage.output_tokens.saturating_add(sub_out);
                                c.usage = total_usage;
                                self.emit(StreamEvent::Usage {
                                    run_id: run.id,
                                    task_id: run.task_id,
                                    usage: TokenUsage {
                                        input_tokens: sub_in,
                                        output_tokens: sub_out,
                                    },
                                });
                            }
                            let summary = SubagentManager::format_batch_summary(&results);
                            let any_ok = results
                                .iter()
                                .any(|r| r.status == SubagentStatus::Completed);
                            ToolExecution {
                                ok: any_ok,
                                output: summary,
                            }
                        } else {
                            if tc.name == "run_command" {
                                zcode_tools::run_command_with_stderr(
                                    &tool_ctx,
                                    &parsed_args,
                                    &mut stderr,
                                )
                                .await
                            } else {
                                execute_tool(&tool_ctx, &tc.name, &tc.arguments).await
                            }
                        }
                    }
                };

                let snapshot_failed = if let Some(path) = changed {
                    let steps_clone = steps.clone();
                    let ordinal = progress.ordinal;
                    tokio::task::spawn_blocking(move || steps_clone.after(ordinal, &path))
                        .await
                        .map_or(true, |r| r.is_err())
                } else {
                    false
                };
                // 5. PostToolUse Hooks
                let post_payload = json!({
                    "run_id": run.id,
                    "task_id": run.task_id,
                    "tool": tc.name,
                    "ok": exec.ok,
                    "output_preview": exec.output.chars().take(512).collect::<String>(),
                });
                let _ = caps
                    .run_hooks(
                        HookEvent::PostToolUse,
                        Some(&tc.name),
                        &post_payload,
                        &workspace_root,
                        HOOK_TIMEOUT,
                    )
                    .await;

                let preview: String = exec.output.chars().take(400).collect();
                self.emit(StreamEvent::ToolResult {
                    run_id: run.id,
                    task_id: run.task_id,
                    tool: tc.name.clone(),
                    call_id: tc.id.clone(),
                    ok: exec.ok,
                    preview,
                });

                let live_out = continuous::compact_tool_output(
                    &exec.output,
                    continuous::LIVE_TOOL_OUTPUT_MAX_CHARS,
                );
                let saved_out = continuous::compact_tool_output(
                    &exec.output,
                    continuous::SAVED_TOOL_OUTPUT_MAX_CHARS,
                );
                let record = (tc.name.clone(), tc.id.clone(), saved_out.clone());
                c.history.push(ChatMessage::tool_result(
                    tc.id.clone(),
                    tc.name.clone(),
                    saved_out,
                ));
                chat.push(ChatMessage::tool_result(tc.id, tc.name, live_out));
                c.pending.pop_front();
                progress.in_flight = false;
                let repeated = continuous::record(&mut progress, key, stderr.as_deref());
                let oscillated = continuous::record_oscillation(&mut recent_sigs, key);
                let why = if snapshot_failed {
                    Some("checkpoint")
                } else if repeated {
                    Some("stderr")
                } else if oscillated {
                    Some("loop")
                } else {
                    None
                };
                self.save_step(run, &mut progress, &c, why, Some(record))
                    .await?;
                if why.is_some() {
                    return Ok(());
                }
            }
        }
    }
}

fn summarize_tool_args(args: &Value) -> String {
    if let Some(path) = args.get("path").and_then(Value::as_str) {
        return path.to_string();
    }
    if let Some(cmd) = args.get("command").and_then(Value::as_str) {
        return cmd.chars().take(120).collect();
    }
    String::new()
}

fn compute_preview_diff(
    workspace_root: &std::path::Path,
    tool: &str,
    args: &Value,
) -> Option<String> {
    if tool == "write_file" {
        let rel = args.get("path").and_then(Value::as_str)?;
        let content = args.get("content").and_then(Value::as_str)?;
        let before = std::fs::read_to_string(workspace_root.join(rel)).unwrap_or_default();
        let diff = unified_diff(rel, &before, content, 2);
        return (!diff.is_empty()).then_some(diff);
    }
    if tool == "edit_file" {
        let rel = args.get("path").and_then(Value::as_str)?;
        let old = args
            .get("old_str")
            .or_else(|| args.get("search"))
            .and_then(Value::as_str)?;
        let new = args
            .get("new_str")
            .or_else(|| args.get("replace"))
            .and_then(Value::as_str)?;
        let before = std::fs::read_to_string(workspace_root.join(rel)).ok()?;
        let after = before.replacen(old, new, 1);
        let diff = unified_diff(rel, &before, &after, 2);
        return (!diff.is_empty()).then_some(diff);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use std::sync::atomic::AtomicUsize;
    use tempfile::tempdir;
    use tokio::net::TcpListener;
    use zcode_core::{ApiFormat, Submission};

    #[tokio::test]
    async fn full_agent_loop_executes_tool_and_saves_assistant_reply() {
        check_completion(false).await;
    }

    #[tokio::test]
    async fn explicit_completion_skips_trailing_write_and_extra_request() {
        check_completion(true).await;
    }

    async fn check_completion(explicit: bool) {
        let turn = Arc::new(AtomicUsize::new(0));
        let turn_clone = turn.clone();
        let mock_app = Router::new().route(
            "/chat/completions",
            post(move || {
                let step = turn_clone.fetch_add(1, Ordering::SeqCst);
                async move {
                    if step == 0 {
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_w1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"note.txt\\\",\\\"content\\\":\\\"hello from rust agent\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8}}\n\n",
                            "data: [DONE]\n\n"
                        )
                    } else if explicit && step == 1 {
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"end\",\"function\":{\"name\":\"finish_task\",\"arguments\":\"{\\\"summary\\\":\\\"Created note.txt\\\"}\"}},{\"index\":1,\"id\":\"extra\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"extra.txt\\\",\\\"content\\\":\\\"unrequested\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":12}}\n\n",
                            "data: [DONE]\n\n"
                        )
                    } else {
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"Файл note.txt успешно создан.\"},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":12}}\n\n",
                            "data: [DONE]\n\n"
                        )
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let state_dir = dir.path().join(".state");

        let store = Arc::new(Mutex::new(Store::open(&state_dir).unwrap()));
        let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir).unwrap()));
        let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir).unwrap()));

        providers
            .lock()
            .unwrap()
            .upsert(ProviderProfile {
                id: "local-mock".into(),
                name: "Local Mock".into(),
                base_url: format!("http://{addr}"),
                format: ApiFormat::OpenAiChat,
                api_key: "sk-mock".into(),
                models: vec!["test-model".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: Vec::new(),
                rr_cursor: 0,
            })
            .unwrap();
        projects
            .lock()
            .unwrap()
            .upsert("myproj".into(), "My Project".into(), proj_dir.clone())
            .unwrap();

        let task_id = store
            .lock()
            .unwrap()
            .update(|w| {
                w.submit_with_custom_project(
                    Submission {
                        model: "test-model".into(),
                        provider: "local-mock".into(),
                        references: String::new(),
                        project: "myproj".into(),
                        effort: Effort::Medium,
                        id: 0,
                        text: "Create note.txt".into(),
                        mode: Mode::Code,
                        file: String::new(),
                    },
                    true,
                )
            })
            .unwrap();

        let runtime = AgentRuntime::new(
            dir.path().to_path_buf(),
            state_dir,
            store.clone(),
            providers,
            projects,
            BrowserController::new(vec![]),
        );
        runtime.start_worker();
        runtime.wake_worker();

        for _ in 0..50 {
            let done = {
                let snap = store.lock().unwrap().snapshot();
                snap.latest_run_for_task(task_id)
                    .is_some_and(|r| r.status == RunStatus::Completed)
            };
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let snap = store.lock().unwrap().snapshot();
        let run = snap.latest_run_for_task(task_id).unwrap();
        assert_eq!(run.status, RunStatus::Completed, "err={:?}", run.error);
        assert_eq!(
            std::fs::read_to_string(proj_dir.join("note.txt")).unwrap(),
            "hello from rust agent"
        );
        let task = snap.task(task_id).unwrap();
        assert_eq!(task.messages.len(), 3);
        assert_eq!(task.messages[2].role, MessageRole::Assistant);
        assert!(task.messages[2].text.contains("note.txt"));
        assert_eq!(turn.load(Ordering::SeqCst), 2);
        assert!(!proj_dir.join("extra.txt").exists());
        if explicit {
            assert_eq!(task.messages[2].text, "Created note.txt");
        }
        assert_eq!(snap.total_usage().input_tokens, 30);
        assert_eq!(snap.total_usage().output_tokens, 20);
    }

    #[tokio::test]
    async fn cancel_pending_http_before_first_delta() {
        let started = Arc::new(Notify::new());
        let signal = started.clone();
        let mock_app = Router::new().route(
            "/chat/completions",
            post(move || {
                let signal = signal.clone();
                async move {
                    signal.notify_one();
                    std::future::pending::<String>().await
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let state_dir = dir.path().join(".state");

        let store = Arc::new(Mutex::new(Store::open(&state_dir).unwrap()));
        let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir).unwrap()));
        let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir).unwrap()));

        providers
            .lock()
            .unwrap()
            .upsert(ProviderProfile {
                id: "local-mock".into(),
                name: "Local Mock".into(),
                base_url: format!("http://{addr}"),
                format: ApiFormat::OpenAiChat,
                api_key: "sk-mock".into(),
                models: vec!["test-model".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: Vec::new(),
                rr_cursor: 0,
            })
            .unwrap();
        projects
            .lock()
            .unwrap()
            .upsert("myproj".into(), "My Project".into(), proj_dir.clone())
            .unwrap();

        let task_id = store
            .lock()
            .unwrap()
            .update(|w| {
                w.submit_with_custom_project(
                    Submission {
                        model: "test-model".into(),
                        provider: "local-mock".into(),
                        references: String::new(),
                        project: "myproj".into(),
                        effort: Effort::Medium,
                        id: 0,
                        text: "Create note.txt".into(),
                        mode: Mode::Code,
                        file: String::new(),
                    },
                    true,
                )
            })
            .unwrap();

        providers
            .lock()
            .unwrap()
            .add_slot("local-mock", "B".into(), "sk-other".into())
            .unwrap();
        let runtime = AgentRuntime::new(
            dir.path().to_path_buf(),
            state_dir.clone(),
            store.clone(),
            providers,
            projects,
            BrowserController::new(vec![]),
        );

        let run = store
            .lock()
            .unwrap()
            .update_with(|w| w.start_next_run())
            .unwrap()
            .unwrap();
        let id = run.id;
        let runner = runtime.clone();
        let task = tokio::spawn(async move {
            runner.execute_run(run).await;
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        runtime.request_cancel(id);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            runtime.session_api(task_id, None).unwrap()["status"],
            "cancelled"
        );
    }
    #[tokio::test]
    async fn sixty_tools_without_extension_and_failover() {
        let count = Arc::new(AtomicUsize::new(0));
        let turn = count.clone();
        let mock_app=Router::new().route("/chat/completions",post(move |headers:axum::http::HeaderMap,axum::Json(body):axum::Json<Value>|{
            let n=turn.fetch_add(1,Ordering::SeqCst);
            async move{
                let key=headers["authorization"].to_str().unwrap();
                if n==0{
                    assert_eq!(key,"Bearer sk-mock");
                    return String::from("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {\"error\":{\"code\":429}}\n\n")
                }
                assert_eq!(key,"Bearer sk-other");
                if n==61 {
                    let text=body.to_string();
                    assert!(text.contains("Prior tool results"));
                    assert!(text.contains("Create note.txt"));
                    assert!(text.contains("call-60"));
                    assert!(!text.contains("call-1\""));
                }
                let choice=if n<=60 {
                    json!({"delta":{"tool_calls":[{"index":0,"id":format!("call-{n}"),"function":{"name":"list_dir","arguments":json!({"path":".","n":n}).to_string()}}]},"finish_reason":"tool_calls"})
                }else{json!({"delta":{"content":"finished"},"finish_reason":"stop"})};
                format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[choice]}))
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let state_dir = dir.path().join(".state");

        let store = Arc::new(Mutex::new(Store::open(&state_dir).unwrap()));
        let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir).unwrap()));
        let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir).unwrap()));

        providers
            .lock()
            .unwrap()
            .upsert(ProviderProfile {
                id: "local-mock".into(),
                name: "Local Mock".into(),
                base_url: format!("http://{addr}"),
                format: ApiFormat::OpenAiChat,
                api_key: "sk-mock".into(),
                models: vec!["test-model".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: Vec::new(),
                rr_cursor: 0,
            })
            .unwrap();
        projects
            .lock()
            .unwrap()
            .upsert("myproj".into(), "My Project".into(), proj_dir.clone())
            .unwrap();

        let task_id = store
            .lock()
            .unwrap()
            .update(|w| {
                w.submit_with_custom_project(
                    Submission {
                        model: "test-model".into(),
                        provider: "local-mock".into(),
                        references: String::new(),
                        project: "myproj".into(),
                        effort: Effort::Medium,
                        id: 0,
                        text: "Create note.txt".into(),
                        mode: Mode::Code,
                        file: String::new(),
                    },
                    true,
                )
            })
            .unwrap();

        providers
            .lock()
            .unwrap()
            .add_slot("local-mock", "B".into(), "sk-other".into())
            .unwrap();
        let runtime = AgentRuntime::new(
            dir.path().to_path_buf(),
            state_dir.clone(),
            store.clone(),
            providers,
            projects,
            BrowserController::new(vec![]),
        );

        let run = store
            .lock()
            .unwrap()
            .update_with(|w| w.start_next_run())
            .unwrap()
            .unwrap();
        runtime.set_context_windows(HashMap::from([(
            ("local-mock".into(), "test-model".into()),
            1024,
        )]));
        let mut rx = runtime.subscribe();
        runtime.execute_run(run).await;
        let mut reset = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, StreamEvent::AttemptReset { .. }) {
                reset = true
            }
        }
        assert!(reset);
        let snap = runtime.session_api(task_id, None).unwrap();
        assert_eq!(snap["status"], "completed", "{snap}");
        assert_eq!(snap["step"], 61);
        assert_eq!(count.load(Ordering::SeqCst), 62);
        let w = store.lock().unwrap().snapshot();
        let history = &w.task(task_id).unwrap().messages;
        assert_eq!(history.len(), 62);
        assert_eq!(history.last().unwrap().text, "finished");
    }

    #[tokio::test]
    async fn repeated_tool_pauses_before_execution_and_hint_starts_fresh_phase() {
        let turn = Arc::new(AtomicUsize::new(0));
        let counter = turn.clone();
        let mock_app=Router::new().route("/chat/completions",post(move |axum::Json(body):axum::Json<Value>|{
            let n=counter.fetch_add(1,Ordering::SeqCst);
            async move{
                let text=body.to_string();
                if n==3{assert!(text.contains("skip duplicate"));}
                if n==4{assert!(text.contains("phase one done"));assert!(!text.contains("raw_content_marker"));assert!(text.contains("phase two"));}
                let choice=if n<3{
                    json!({"delta":{"tool_calls":[{"index":0,"id":format!("call-{n}"),"function":{"name":"read_file","arguments":if n==0{r#"{"path":"note.txt","a":1}"#}else{r#"{"a":1, "path":"note.txt"}"#}}}]},"finish_reason":"tool_calls"})
                }else{json!({"delta":{"content":if n==3{"phase one done"}else{"completed"}},"finish_reason":"stop"})};
                format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[choice]}))
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let state_dir = dir.path().join(".state");

        let store = Arc::new(Mutex::new(Store::open(&state_dir).unwrap()));
        let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir).unwrap()));
        let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir).unwrap()));

        providers
            .lock()
            .unwrap()
            .upsert(ProviderProfile {
                id: "local-mock".into(),
                name: "Local Mock".into(),
                base_url: format!("http://{addr}"),
                format: ApiFormat::OpenAiChat,
                api_key: "sk-mock".into(),
                models: vec!["test-model".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: Vec::new(),
                rr_cursor: 0,
            })
            .unwrap();
        projects
            .lock()
            .unwrap()
            .upsert("myproj".into(), "My Project".into(), proj_dir.clone())
            .unwrap();

        let task_id = store
            .lock()
            .unwrap()
            .update(|w| {
                w.submit_with_custom_project(
                    Submission {
                        model: "test-model".into(),
                        provider: "local-mock".into(),
                        references: String::new(),
                        project: "myproj".into(),
                        effort: Effort::Medium,
                        id: 0,
                        text: "Create note.txt".into(),
                        mode: Mode::Code,
                        file: String::new(),
                    },
                    true,
                )
            })
            .unwrap();

        providers
            .lock()
            .unwrap()
            .add_slot("local-mock", "B".into(), "sk-other".into())
            .unwrap();
        let runtime = AgentRuntime::new(
            dir.path().to_path_buf(),
            state_dir.clone(),
            store.clone(),
            providers,
            projects,
            BrowserController::new(vec![]),
        );

        std::fs::write(proj_dir.join("note.txt"), "raw_content_marker").unwrap();
        let state = runtime.session_api(task_id, None).unwrap();
        runtime.session_api(task_id,Some(json!({"action":"approvePlan","runId":state["runId"],"revision":state["revision"],"phases":["phase one","phase two"]}))).unwrap();
        let run = store
            .lock()
            .unwrap()
            .update_with(|w| w.start_next_run())
            .unwrap()
            .unwrap();
        runtime.execute_run(run).await;
        let snap = runtime.session_api(task_id, None).unwrap();
        assert_eq!(snap["pause"], "loop", "{snap}");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .snapshot()
                .task(task_id)
                .unwrap()
                .messages
                .len(),
            3
        );
        runtime.session_api(task_id,Some(json!({"action":"hint","hint":"skip duplicate","runId":snap["runId"],"revision":snap["revision"]}))).unwrap();
        let run = store
            .lock()
            .unwrap()
            .update_with(|w| w.start_next_run())
            .unwrap()
            .unwrap();
        runtime.execute_run(run).await;
        let state = runtime.session_api(task_id, None).unwrap();
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(state["step"], 1);
        assert_eq!(state["phases"][0]["summary"], "phase one done");
        assert_eq!(state["phases"][1]["done"], true);
        assert_eq!(turn.load(Ordering::SeqCst), 5);
        assert!(state_dir.join("phase-1-1-0.json").is_file());
    }

    #[tokio::test]
    async fn parallel_readonly_tools_batch_executes_and_preserves_order() {
        let turn = Arc::new(AtomicUsize::new(0));
        let counter = turn.clone();
        let mock_app = Router::new().route(
            "/chat/completions",
            post(move |axum::Json(body): axum::Json<Value>| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        let calls = json!([
                            {"index":0,"id":"r1","function":{"name":"read_file","arguments":r#"{"path":"a.txt"}"#}},
                            {"index":1,"id":"r2","function":{"name":"read_file","arguments":r#"{"path":"b.txt"}"#}},
                            {"index":2,"id":"r3","function":{"name":"read_file","arguments":r#"{"path":"c.txt"}"#}}
                        ]);
                        format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]})
                        )
                    } else {
                        let msgs = body["messages"].as_array().unwrap();
                        let tool_msgs: Vec<_> = msgs
                            .iter()
                            .filter(|m| m["role"] == "tool")
                            .collect();
                        assert_eq!(tool_msgs.len(), 3);
                        assert_eq!(tool_msgs[0]["tool_call_id"], "r1");
                        assert!(tool_msgs[0]["content"].as_str().unwrap().contains("ALPHA"));
                        assert_eq!(tool_msgs[1]["tool_call_id"], "r2");
                        assert!(tool_msgs[1]["content"].as_str().unwrap().contains("BETA"));
                        assert_eq!(tool_msgs[2]["tool_call_id"], "r3");
                        assert!(tool_msgs[2]["content"].as_str().unwrap().contains("GAMMA"));
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Read all 3 in parallel\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(proj_dir.join("a.txt"), "ALPHA").unwrap();
        std::fs::write(proj_dir.join("b.txt"), "BETA").unwrap();
        std::fs::write(proj_dir.join("c.txt"), "GAMMA").unwrap();
        let state_dir = dir.path().join(".state");

        let store = Arc::new(Mutex::new(Store::open(&state_dir).unwrap()));
        let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir).unwrap()));
        let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir).unwrap()));
        providers
            .lock()
            .unwrap()
            .upsert(ProviderProfile {
                id: "local-mock".into(),
                name: "Local Mock".into(),
                base_url: format!("http://{addr}"),
                format: ApiFormat::OpenAiChat,
                api_key: "sk-mock".into(),
                models: vec!["test-model".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: Vec::new(),
                rr_cursor: 0,
            })
            .unwrap();
        projects
            .lock()
            .unwrap()
            .upsert("myproj".into(), "My Project".into(), proj_dir)
            .unwrap();

        let task_id = store
            .lock()
            .unwrap()
            .update(|w| {
                w.submit_with_custom_project(
                    Submission {
                        model: "test-model".into(),
                        provider: "local-mock".into(),
                        references: String::new(),
                        project: "myproj".into(),
                        effort: Effort::Medium,
                        id: 0,
                        text: "Read a, b, c".into(),
                        mode: Mode::Code,
                        file: String::new(),
                    },
                    true,
                )
            })
            .unwrap();
        let runtime = AgentRuntime::new(
            dir.path().to_path_buf(),
            state_dir,
            store.clone(),
            providers,
            projects,
            BrowserController::new(vec![]),
        );
        let run = store
            .lock()
            .unwrap()
            .update_with(|w| w.start_next_run())
            .unwrap()
            .unwrap();
        runtime.execute_run(run).await;
        let snap = store.lock().unwrap().snapshot();
        assert_eq!(snap.latest_run_for_task(task_id).unwrap().status, RunStatus::Completed);
        assert_eq!(turn.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn context_overflow_auto_compacts_and_recovers() {
        let turn = Arc::new(AtomicUsize::new(0));
        let counter = turn.clone();
        let mock_app = Router::new().route(
            "/chat/completions",
            post(move |axum::Json(body): axum::Json<Value>| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        (
                            axum::http::StatusCode::OK,
                            format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"big1","function":{"name":"read_file","arguments":r#"{"path":"big.txt"}"#}}]},"finish_reason":"tool_calls"}]})
                            ),
                        )
                    } else if n == 1 {
                        (
                            axum::http::StatusCode::OK,
                            format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"big2","function":{"name":"read_file","arguments":r#"{"path":"small.txt"}"#}}]},"finish_reason":"tool_calls"}]})
                            ),
                        )
                    } else if n == 2 {
                        // Simulate provider returning 400 maximum context length exceeded
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            r#"{"error":{"message":"This model's maximum context length is 4096 tokens"}}"#.to_string(),
                        )
                    } else {
                        // After emergency forced compaction, big.txt raw content should be folded
                        assert!(body.to_string().contains("Prior tool results"));
                        (
                            axum::http::StatusCode::OK,
                            "data: {\"choices\":[{\"delta\":{\"content\":\"Recovered after overflow\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string(),
                        )
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(proj_dir.join("big.txt"), "payload line\n".repeat(400)).unwrap();
        std::fs::write(proj_dir.join("small.txt"), "ok").unwrap();
        let state_dir = dir.path().join(".state");

        let store = Arc::new(Mutex::new(Store::open(&state_dir).unwrap()));
        let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir).unwrap()));
        let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir).unwrap()));
        providers
            .lock()
            .unwrap()
            .upsert(ProviderProfile {
                id: "local-mock".into(),
                name: "Local Mock".into(),
                base_url: format!("http://{addr}"),
                format: ApiFormat::OpenAiChat,
                api_key: "sk-mock".into(),
                models: vec!["test-model".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: Vec::new(),
                rr_cursor: 0,
            })
            .unwrap();
        projects
            .lock()
            .unwrap()
            .upsert("myproj".into(), "My Project".into(), proj_dir)
            .unwrap();

        let task_id = store
            .lock()
            .unwrap()
            .update(|w| {
                w.submit_with_custom_project(
                    Submission {
                        model: "test-model".into(),
                        provider: "local-mock".into(),
                        references: String::new(),
                        project: "myproj".into(),
                        effort: Effort::Medium,
                        id: 0,
                        text: "Inspect big and small".into(),
                        mode: Mode::Code,
                        file: String::new(),
                    },
                    true,
                )
            })
            .unwrap();
        let runtime = AgentRuntime::new(
            dir.path().to_path_buf(),
            state_dir,
            store.clone(),
            providers,
            projects,
            BrowserController::new(vec![]),
        );
        let run = store
            .lock()
            .unwrap()
            .update_with(|w| w.start_next_run())
            .unwrap()
            .unwrap();
        runtime.execute_run(run).await;
        let snap = store.lock().unwrap().snapshot();
        assert_eq!(snap.latest_run_for_task(task_id).unwrap().status, RunStatus::Completed);
        assert_eq!(turn.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn subagent_parallel_tools_and_parent_token_accounting() {
        let mock_app = Router::new().route(
            "/chat/completions",
            post(move |axum::Json(body): axum::Json<Value>| async move {
                let text = body.to_string();
                let is_subagent = text.contains("исследовательский субагент");
                if !is_subagent {
                    if !text.contains("Subagent batch summary") {
                        let args = json!({
                            "tasks": [{
                                "profile": "Explore",
                                "role": "Reader",
                                "prompt": "Read f1 and f2"
                            }]
                        })
                        .to_string();
                        format!(
                            "data: {}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\ndata: [DONE]\n\n",
                            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"sub_call","function":{"name":"invoke_subagents","arguments":args}}]},"finish_reason":"tool_calls"}]})
                        )
                    } else {
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Subagent done\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":10}}\n\ndata: [DONE]\n\n".to_string()
                    }
                } else if !text.contains("VAL_ONE") {
                    let calls = json!([
                        {"index":0,"id":"sr1","function":{"name":"read_file","arguments":r#"{"path":"f1.txt"}"#}},
                        {"index":1,"id":"sr2","function":{"name":"read_file","arguments":r#"{"path":"f2.txt"}"#}}
                    ]);
                    format!(
                        "data: {}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":30}}}}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]})
                    )
                } else {
                    assert!(text.contains("VAL_TWO"));
                    let finish_args = json!({"summary": "Found VAL_ONE and VAL_TWO"}).to_string();
                    format!(
                        "data: {}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":150,\"completion_tokens\":40}}}}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"sf1","function":{"name":"finish_task","arguments":finish_args}}]},"finish_reason":"tool_calls"}]})
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(proj_dir.join("f1.txt"), "VAL_ONE").unwrap();
        std::fs::write(proj_dir.join("f2.txt"), "VAL_TWO").unwrap();
        let state_dir = dir.path().join(".state");

        let store = Arc::new(Mutex::new(Store::open(&state_dir).unwrap()));
        let providers = Arc::new(Mutex::new(ProviderStore::open(&state_dir).unwrap()));
        let projects = Arc::new(Mutex::new(ProjectStore::open(&state_dir).unwrap()));
        providers
            .lock()
            .unwrap()
            .upsert(ProviderProfile {
                id: "local-mock".into(),
                name: "Local Mock".into(),
                base_url: format!("http://{addr}"),
                format: ApiFormat::OpenAiChat,
                api_key: "sk-mock".into(),
                models: vec!["test-model".into()],
                enabled: true,
                pool_policy: zcode_core::PoolPolicy::Smart,
                key_pool: Vec::new(),
                rr_cursor: 0,
            })
            .unwrap();
        projects
            .lock()
            .unwrap()
            .upsert("myproj".into(), "My Project".into(), proj_dir)
            .unwrap();

        let task_id = store
            .lock()
            .unwrap()
            .update(|w| {
                w.submit_with_custom_project(
                    Submission {
                        model: "test-model".into(),
                        provider: "local-mock".into(),
                        references: String::new(),
                        project: "myproj".into(),
                        effort: Effort::Medium,
                        id: 0,
                        text: "Use subagent".into(),
                        mode: Mode::Code,
                        file: String::new(),
                    },
                    true,
                )
            })
            .unwrap();
        let runtime = AgentRuntime::new(
            dir.path().to_path_buf(),
            state_dir,
            store.clone(),
            providers,
            projects,
            BrowserController::new(vec![]),
        );
        let run = store
            .lock()
            .unwrap()
            .update_with(|w| w.start_next_run())
            .unwrap()
            .unwrap();
        runtime.execute_run(run).await;
        let snap = store.lock().unwrap().snapshot();
        assert_eq!(snap.latest_run_for_task(task_id).unwrap().status, RunStatus::Completed);
        // Parent (10+20 in, 5+10 out) + Subagent (100+150 in, 30+40 out) = 280 in, 85 out!
        assert_eq!(snap.total_usage().input_tokens, 280);
        assert_eq!(snap.total_usage().output_tokens, 85);
    }
}
