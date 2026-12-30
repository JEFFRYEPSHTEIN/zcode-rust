use super::*;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use zcode_core::{
    Failure, Workspace, now,
    state::{Phase, Progress},
};
use zcode_llm::ToolCall;
use zcode_tools::diff_edit::StepStore;

#[derive(Default, serde::Deserialize, Serialize)]
pub(super) struct Continuation {
    pub history: Vec<ChatMessage>,
    pub pending: VecDeque<ToolCall>,
    pub hints: Vec<String>,
    pub usage: TokenUsage,
    pub phase_active: bool,
    pub completed: bool,
    #[serde(default)]
    pub memory: String,
    #[serde(default)]
    pub previous_prompt: Option<(u64, u64)>,
}
impl Continuation {
    pub fn restore(p: &mut Progress) -> Result<Self, String> {
        let mut c: Self = if p.continuation.is_null() {
            Self::default()
        } else {
            serde_json::from_value(p.continuation.take())
                .map_err(|_| "Не удалось восстановить шаг")?
        };
        if let Some(hint) = p.hint.take() {
            for tc in c.pending.drain(..) {
                c.history.push(ChatMessage::tool_result(
                    tc.id,
                    tc.name,
                    "Skipped by user. Do not retry automatically.",
                ));
            }
            c.hints.push(hint.clone());
            c.history.push(ChatMessage::user(hint));
            p.last_tool = None;
            p.last_stderr = None;
            p.in_flight = false;
            p.allow_once = false;
        }
        Ok(c)
    }
}
pub(super) fn digest(value: impl Hash) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}
pub(super) fn signature(name: &str, args: &Value) -> u64 {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut ks: Vec<_> = o.keys().collect();
                ks.sort();
                Value::Object(ks.into_iter().map(|k| (k.clone(), sorted(&o[k]))).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            _ => v.clone(),
        }
    }
    digest((name, sorted(args).to_string()))
}
fn current(w: &Workspace, tid: u64) -> Option<&Run> {
    w.runs
        .iter()
        .find(|r| r.task_id == tid && r.status.is_active())
        .or_else(|| w.latest_run_for_task(tid))
}
fn plan(v: &Value) -> Result<Vec<Phase>, Failure> {
    let titles = v
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 32)
        .ok_or(Failure::Invalid)?;
    titles
        .iter()
        .map(|v| {
            let title = v
                .as_str()
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty() && s.chars().count() <= 240 && !s.chars().any(char::is_control)
                })
                .ok_or(Failure::Invalid)?;
            Ok(Phase {
                title: title.into(),
                ..Default::default()
            })
        })
        .collect()
}
fn transition(w: &mut Workspace, tid: u64, input: &Value) -> Result<(u64, RunStatus), Failure> {
    let r = current(w, tid);
    let id = r.map_or(0, |r| r.id);
    let rev = r.map_or(0, |r| r.progress.revision);
    if input["runId"].as_u64() != Some(id) || input["revision"].as_u64() != Some(rev) {
        return Err(Failure::Invalid);
    }
    let action = input["action"].as_str().ok_or(Failure::Invalid)?;
    if action == "approvePlan" && r.is_none_or(|r| r.status.is_terminal()) {
        if w.plans.contains_key(&tid) {
            return Err(Failure::Invalid);
        }
        w.plans.insert(tid, plan(&input["phases"])?);
        if let Some(r) = w.runs.iter_mut().find(|r| r.id == id) {
            r.progress.revision += 1
        }
        return Ok((id, RunStatus::Completed));
    }
    let r = w
        .runs
        .iter_mut()
        .find(|r| r.id == id)
        .ok_or(Failure::Missing)?;
    let p = &mut r.progress;
    let why = p.pause.as_deref().unwrap_or("");
    if action == "approvePlan"
        && matches!(r.status, RunStatus::Running | RunStatus::Queued)
        && p.phases.is_empty()
    {
        p.phases = plan(&input["phases"])?;
        p.revision += 1;
        return Ok((id, r.status));
    }
    if r.status != RunStatus::Paused {
        return Err(Failure::Invalid);
    }
    match action {
        "cancel" => {
            p.revision += 1;
            p.pause = None;
            p.continuation = Value::Null;
            w.cancel_run(id)?;
            return Ok((id, RunStatus::Cancelled));
        }
        "extend" if matches!(why, "limit" | "loop" | "stderr") => {
            p.error_streak = 0;
            p.tool_streak = 0;
            p.allow_once = why == "loop";
        }
        "hint" if matches!(why, "limit" | "loop" | "stderr") => {
            let hint = input["hint"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 16000)
                .ok_or(Failure::Invalid)?;
            p.hint = Some(hint.into());
        }
        "retry" if why == "budget" => {
            p.budget_mark = p.spent;
        }
        "reconcile" if why == "unknown" => {
            let note = input["hint"].as_str().unwrap_or("").trim();
            if note.len() > 16000 {
                return Err(Failure::Invalid);
            }
            p.hint = Some(format!(
                "Previous action outcome uncertain. Check files before proceeding; never repeat it blindly. {note}"
            ));
        }
        "retry" if matches!(why, "exhausted" | "recovered" | "checkpoint") => {}
        _ => return Err(Failure::Invalid),
    }
    p.revision += 1;
    p.pause = None;
    r.status = RunStatus::Queued;
    r.updated = now();
    Ok((id, r.status))
}

impl AgentRuntime {
    // A summary is published only by the Workspace transaction which references it.
    // The user's CLAUDE.md / AGENTS.md is never a phase journal.
    pub(super) async fn save_phase_memory(
        &self,
        run: &Run,
        index: usize,
        phase: &Phase,
    ) -> Result<(), String> {
        let dir = self.state_dir.clone();
        let file = format!("phase-{}-{}-{}.json", run.task_id, run.id, index);
        let bytes = serde_json::to_vec(phase).map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || {
            let path = dir.join(file);
            if let Ok(existing) = std::fs::read(&path)
                && existing == bytes
            {
                return Ok(());
            }
            zcode_core::state::write_atomic(&path, &bytes).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub(super) fn phase_summary(&self, raw: &str) -> String {
        let mut clean = raw.to_owned();
        if let Ok(g) = self.providers.lock() {
            for p in &g.registry().providers {
                for key in std::iter::once(&p.api_key).chain(p.key_pool.iter().map(|s| &s.api_key))
                {
                    if !key.trim().is_empty() {
                        clean = clean.replace(key.trim(), "[redacted]")
                    }
                }
            }
        }
        clean
            .lines()
            .filter(|s| {
                let lower = s.to_ascii_lowercase();
                ![
                    "password",
                    "secret",
                    "api_key",
                    "api-key",
                    "bearer ",
                    "token=",
                    "sk-",
                    "private key",
                    "пароль",
                ]
                .iter()
                .any(|k| lower.contains(k))
            })
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .take(3600)
            .collect()
    }
    pub fn state_path(&self) -> &std::path::Path {
        self.state_dir.as_ref()
    }
    pub fn session_api(&self, tid: u64, input: Option<Value>) -> Result<Value, String> {
        let mut guard = self.store.lock().map_err(|_| "Store lock")?;
        let snap = guard.snapshot();
        let task = snap.task(tid).ok_or("Задача не найдена")?;
        let root = self.resolve_workspace_root(&task.project);
        if let Some(v) = input {
            if v["action"] == "rollbackStep" {
                if snap.runs.iter().any(|other| {
                    other.status.is_active()
                        && snap
                            .task(other.task_id)
                            .is_some_and(|t| self.resolve_workspace_root(&t.project) == root)
                }) {
                    return Err("Дождитесь завершения активных задач проекта".into());
                }
                let r = current(&snap, tid).ok_or("Нет запуска")?;
                if !r.status.is_terminal()
                    || v["runId"] != r.id
                    || v["revision"] != r.progress.revision
                {
                    return Err("Состояние изменилось. Обновите чат".into());
                }
                let step = v["step"]
                    .as_u64()
                    .filter(|n| *n > 0 && *n <= r.progress.ordinal as u64)
                    .ok_or("Неверный шаг")? as usize;
                StepStore::new(&self.state_dir, &root, tid, r.id)?.rollback(step)?;
                guard
                    .update_with(|w| {
                        let r = w
                            .runs
                            .iter_mut()
                            .find(|x| x.id == r.id)
                            .ok_or(Failure::Missing)?;
                        r.progress.revision += 1;
                        Ok(())
                    })
                    .map_err(|_| "Не удалось обновить состояние отката")?;
            } else {
                let (id, status) = guard
                    .update_with(|w| transition(w, tid, &v))
                    .map_err(|_| "Действие устарело или недоступно")?;
                if status == RunStatus::Cancelled {
                    self.emit(StreamEvent::RunStatus {
                        run_id: id,
                        task_id: tid,
                        status,
                        detail: None,
                    });
                }
                if status == RunStatus::Queued {
                    self.wake_worker()
                }
            }
        }
        let w = guard.snapshot();
        drop(guard);
        let r = current(&w, tid);
        let default = Progress::default();
        let p = r.map_or(&default, |r| &r.progress);
        let id = r.map_or(0, |r| r.id);
        let checkpoints = if r.is_some_and(|r| r.status.is_terminal() && p.ordinal > 0) {
            StepStore::new(&self.state_dir, &root, tid, id)?.list()?
        } else {
            vec![]
        };
        Ok(
            json!({"runId":id,"revision":p.revision,"status":r.map(|r|json!(r.status)).unwrap_or(json!("idle")),
            "step":p.step,"spent":p.spent,"pause":p.pause,"contextTokens":p.context_tokens,"estimated":p.estimated,
            "pendingPlan":w.plans.contains_key(&tid),"phases":w.plans.get(&tid).unwrap_or(&p.phases),"checkpoints":checkpoints}),
        )
    }

    pub(super) async fn save_step(
        &self,
        run: &Run,
        p: &mut Progress,
        c: &Continuation,
        reason: Option<&str>,
        tool: Option<(String, String, String)>,
    ) -> Result<(), String> {
        self.save_step_tools(run, p, c, reason, tool.into_iter().collect())
            .await
    }

    pub(super) async fn save_step_tools(
        &self,
        run: &Run,
        p: &mut Progress,
        c: &Continuation,
        reason: Option<&str>,
        tools: Vec<(String, String, String)>,
    ) -> Result<(), String> {
        let store = self.store.clone();
        let (rid, tid) = (run.id, run.task_id);
        let mut next = p.clone();
        next.continuation = serde_json::to_value(c).map_err(|e| e.to_string())?;
        let reason_for_store = reason.map(str::to_owned);
        let (rev, phases) = tokio::task::spawn_blocking(move || {
            let mut store = store.lock().map_err(|_| "Store lock")?;
            store
                .update_with(|w| {
                    let r = w
                        .runs
                        .iter_mut()
                        .find(|r| r.id == rid && r.status == RunStatus::Running)
                        .ok_or(Failure::Invalid)?;
                    if next.phases.is_empty() {
                        next.phases.clone_from(&r.progress.phases)
                    }
                    next.revision = r.progress.revision + 1;
                    let completed = next
                        .phases
                        .iter()
                        .zip(&r.progress.phases)
                        .find(|(after, before)| after.done && !before.done)
                        .and_then(|(phase, _)| phase.summary.clone());
                    r.progress = next;
                    r.updated = now();
                    let result = (r.progress.revision, r.progress.phases.clone());
                    if let Some(summary) = completed {
                        w.append_assistant_message(
                            tid,
                            String::new(),
                            String::new(),
                            summary,
                            None,
                            None,
                        )?;
                    }
                    for (name, id, text) in tools {
                        w.append_tool_message(tid, name, id, text)?;
                    }
                    if let Some(why) = reason_for_store.as_deref() {
                        w.suspend(rid, why)?;
                    }
                    Ok(result)
                })
                .map_err(|_| "Не удалось сохранить шаг")
        })
        .await
        .map_err(|e| e.to_string())??;
        p.revision = rev;
        p.phases = phases;
        if reason.is_some() {
            self.emit(StreamEvent::RunStatus {
                run_id: rid,
                task_id: tid,
                status: RunStatus::Paused,
                detail: reason.map(str::to_owned),
            });
        }
        Ok(())
    }
}
