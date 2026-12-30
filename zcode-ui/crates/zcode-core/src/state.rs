use crate::files;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Code,
    Plan,
    Ask,
    Auto,
    Question,
}

impl Mode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Plan => "plan",
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::Question => "question",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Code => "Код",
            Self::Plan => "План",
            Self::Ask => "Спрашивать перед изменениями",
            Self::Auto => "Автономный режим",
            Self::Question => "Вопрос",
        }
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    #[default]
    Max,
}

impl Effort {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Низкий",
            Self::Medium => "Средний",
            Self::High => "Высокий",
            Self::Max => "Максимальный",
        }
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    #[default]
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    #[serde(default)]
    pub role: MessageRole,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub references: Vec<Reference>,
    #[serde(default)]
    pub effort: Effort,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub mode: Mode,
    pub file: String,
    pub created: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Paused)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "В очереди",
            Self::Running => "Выполняется",
            Self::Paused => "Приостановлено",
            Self::Completed => "Завершено",
            Self::Failed => "Ошибка",
            Self::Cancelled => "Отменено",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Progress {
    pub revision: u64,
    pub step: usize,
    pub ordinal: usize,
    pub tool_streak: u8,
    pub error_streak: u8,
    pub budget_mark: u64,
    pub source_command: Option<String>,
    pub spent: u64,
    pub pause: Option<String>,
    pub context_tokens: Option<u64>,
    pub estimated: bool,
    pub phases: Vec<Phase>,
    pub continuation: serde_json::Value,
    pub in_flight: bool,
    pub hint: Option<String>,
    pub allow_once: bool,
    pub retry_step: bool,
    pub last_tool: Option<u64>,
    pub last_stderr: Option<u64>,
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Phase {
    pub title: String,
    pub done: bool,
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Run {
    #[serde(default)]
    pub progress: Progress,
    pub id: u64,
    pub task_id: u64,
    pub message_index: usize,
    pub status: RunStatus,
    pub created: u64,
    pub updated: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunEvent {
    pub seq: u64,
    pub run_id: u64,
    pub task_id: u64,
    pub status: RunStatus,
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub title: String,
    pub project: String,
    pub pinned: bool,
    pub archived: bool,
    pub messages: Vec<Message>,
}

impl Message {
    pub fn attachment_count(&self) -> usize {
        usize::from(!self.file.is_empty())
            + self
                .references
                .iter()
                .filter(|r| matches!(r.kind, ReferenceKind::Local | ReferenceKind::File))
                .count()
    }
}

impl Task {
    pub fn updated(&self) -> u64 {
        self.messages.last().map_or(0, |m| m.created)
    }
    pub fn matches(&self, needle: &str) -> bool {
        needle.is_empty()
            || self.title.to_lowercase().contains(needle)
            || self.messages.iter().any(|m| {
                [&m.text, &m.file, &m.model, &m.provider]
                    .iter()
                    .any(|value| value.to_lowercase().contains(needle))
                    || m.references.iter().any(|r| {
                        r.label.to_lowercase().contains(needle)
                            || (r.kind == ReferenceKind::File
                                && r.key.to_lowercase().contains(needle))
                    })
            })
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Workspace {
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub runs: Vec<Run>,
    #[serde(default)]
    pub events: Vec<RunEvent>,
    #[serde(default)]
    pub plans: std::collections::BTreeMap<u64, Vec<Phase>>,
    #[serde(default)]
    pub followups: std::collections::BTreeMap<u64, FollowupQueue>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ReferenceKind {
    Local,
    Plugin,
    Agent,
    Chat,
    Workflow,
    File,
    Skill,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    pub kind: ReferenceKind,
    pub label: String,
    #[serde(default)]
    pub key: String,
}

fn valid_label(label: &str, max: usize) -> bool {
    label.chars().count() <= max && !label.chars().any(char::is_control)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FollowupQueue {
    pub items: Vec<Followup>,
    pub hold: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Followup {
    pub input: Submission,
    pub wire: serde_json::Value,
    #[serde(skip)]
    pub editor: Option<serde_json::Value>,
}

impl Followup {
    pub fn validate(&self) -> Result<(), Failure> {
        let input = &self.input;
        if input.text.trim().is_empty()
            || input.text.trim().chars().count() > 12000
            || !valid_label(&input.provider, 96)
            || !valid_label(&input.model, 96)
            || !input.file.is_empty()
            || !input.references.is_empty()
        {
            return Err(Failure::Invalid);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Submission {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub references: String,
    pub project: String,
    #[serde(default)]
    pub effort: Effort,
    #[serde(default)]
    pub id: u64,
    pub text: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub file: String,
}

#[derive(Deserialize)]
pub struct Change {
    pub id: u64,
    pub action: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Failure {
    Invalid,
    Missing,
    Archived,
    Storage,
}

impl Workspace {
    pub fn task(&self, id: u64) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id == id)
    }

    pub fn listed(&self, archived: bool, search: &str) -> Vec<&Task> {
        self.listed_in_project(None, archived, search)
    }

    pub fn listed_in_project(
        &self,
        project: Option<&str>,
        archived: bool,
        search: &str,
    ) -> Vec<&Task> {
        let needle = search.trim().to_lowercase();
        let mut tasks: Vec<_> = self
            .tasks
            .iter()
            .rev()
            .filter(|t| {
                project.is_none_or(|project| t.project == project)
                    && t.archived == archived
                    && t.matches(&needle)
            })
            .collect();
        tasks.sort_by_key(|t| std::cmp::Reverse((t.pinned, t.updated())));
        tasks
    }

    fn next_run_id(&self) -> Result<u64, Failure> {
        self.runs
            .iter()
            .map(|r| r.id)
            .max()
            .map_or(Ok(1), |id| id.checked_add(1).ok_or(Failure::Storage))
    }

    fn next_event_seq(&self) -> Result<u64, Failure> {
        self.events
            .iter()
            .map(|e| e.seq)
            .max()
            .map_or(Ok(1), |seq| seq.checked_add(1).ok_or(Failure::Storage))
    }

    fn push_event(
        &mut self,
        run_id: u64,
        task_id: u64,
        status: RunStatus,
        created: u64,
        detail: Option<String>,
    ) -> Result<u64, Failure> {
        let seq = self.next_event_seq()?;
        self.events.push(RunEvent {
            seq,
            run_id,
            task_id,
            status,
            created,
            detail,
        });
        if self.events.len() > 2000 {
            let drain = self.events.len() - 2000;
            self.events.drain(..drain);
        }
        Ok(seq)
    }

    pub fn submit(&mut self, input: Submission) -> Result<u64, Failure> {
        self.submit_with_custom_project(input, false)
    }

    pub fn submit_with_custom_project(
        &mut self,
        input: Submission,
        allow_custom_project: bool,
    ) -> Result<u64, Failure> {
        let builtin = files::project(&input.project);
        if builtin.is_none() && !allow_custom_project {
            return Err(Failure::Invalid);
        }
        let text = input.text.trim();
        if text.is_empty() || text.chars().count() > 12000 {
            return Err(Failure::Invalid);
        }
        if !input.file.is_empty()
            && let Some(p) = builtin
            && !p.files.contains(&input.file.as_str())
        {
            return Err(Failure::Invalid);
        }
        let references: Vec<Reference> = if input.references.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&input.references).map_err(|_| Failure::Invalid)?
        };
        if !valid_label(&input.model, 96)
            || !valid_label(&input.provider, 96)
            || references.len() > 16
        {
            return Err(Failure::Invalid);
        }
        for item in &references {
            if !valid_label(&item.label, 180) || item.label.trim().is_empty() {
                return Err(Failure::Invalid);
            }
            match item.kind {
                ReferenceKind::Local
                    if item.key.len() == 36
                        && item.key.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') => {}
                ReferenceKind::Chat
                    if item
                        .key
                        .parse::<u64>()
                        .ok()
                        .and_then(|id| self.task(id))
                        .is_some_and(|t| t.project == input.project) => {}
                ReferenceKind::File => {
                    if let Some(p) = builtin
                        && !p.files.contains(&item.key.as_str())
                    {
                        return Err(Failure::Invalid);
                    }
                }
                ReferenceKind::Plugin
                | ReferenceKind::Agent
                | ReferenceKind::Workflow
                | ReferenceKind::Skill
                    if item.key.is_empty() => {}
                _ => return Err(Failure::Invalid),
            }
        }
        let ts = now();
        let message = Message {
            role: MessageRole::User,
            model: input.model,
            provider: input.provider,
            references,
            text: text.into(),
            reasoning: None,
            tool_name: None,
            tool_call_id: None,
            usage: None,
            file: input.file,
            mode: input.mode,
            effort: input.effort,
            created: ts,
        };
        if input.id != 0
            && self
                .active_run_for_task(input.id)
                .is_some_and(|r| r.status == RunStatus::Paused)
        {
            return Err(Failure::Invalid);
        }
        let (task_id, message_index) = if input.id != 0 {
            let task = self
                .tasks
                .iter_mut()
                .find(|t| t.id == input.id && t.project == input.project)
                .ok_or(Failure::Missing)?;
            if task.archived {
                return Err(Failure::Archived);
            }
            let idx = task.messages.len();
            task.messages.push(message);
            (input.id, idx)
        } else {
            let id = self
                .tasks
                .last()
                .map_or(Ok(1), |t| t.id.checked_add(1).ok_or(Failure::Storage))?;
            let title = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(74)
                .collect();
            self.tasks.push(Task {
                id,
                project: input.project,
                title,
                pinned: false,
                archived: false,
                messages: vec![message],
            });
            (id, 0)
        };

        let run_id = self.next_run_id()?;
        self.runs.push(Run {
            progress: Progress {
                phases: self.plans.remove(&task_id).unwrap_or_default(),
                ..Default::default()
            },
            id: run_id,
            task_id,
            message_index,
            status: RunStatus::Queued,
            created: ts,
            updated: ts,
            error: None,
        });
        self.push_event(run_id, task_id, RunStatus::Queued, ts, None)?;
        Ok(task_id)
    }

    pub fn change(&mut self, input: Change) -> Result<u64, Failure> {
        let task = self
            .tasks
            .iter_mut()
            .find(|t| t.id == input.id)
            .ok_or(Failure::Missing)?;
        match input.action.as_str() {
            "rename" if (1..=100).contains(&input.title.trim().chars().count()) => {
                task.title = input.title.trim().into()
            }
            "pin" => task.pinned = true,
            "unpin" => task.pinned = false,
            "archive" => task.archived = true,
            "restore" => task.archived = false,
            _ => return Err(Failure::Invalid),
        }
        Ok(task.id)
    }

    pub fn run(&self, run_id: u64) -> Option<&Run> {
        self.runs.iter().find(|r| r.id == run_id)
    }

    pub fn run_for(&self, task_id: u64, message_index: usize) -> Option<&Run> {
        self.runs
            .iter()
            .rev()
            .find(|r| r.task_id == task_id && r.message_index == message_index)
    }

    pub fn active_run_for_task(&self, task_id: u64) -> Option<&Run> {
        self.runs
            .iter()
            .rev()
            .find(|r| r.task_id == task_id && r.status.is_active())
    }

    pub fn latest_run_for_task(&self, task_id: u64) -> Option<&Run> {
        self.runs.iter().rev().find(|r| r.task_id == task_id)
    }

    pub fn events_since(&self, after_seq: u64, limit: usize) -> Vec<&RunEvent> {
        self.events
            .iter()
            .filter(|e| e.seq > after_seq)
            .take(limit)
            .collect()
    }

    pub fn ready_followup(&self) -> Option<u64> {
        self.followups.iter().find_map(|(&tid, q)| {
            let first = q.items.first()?;
            (q.hold.is_none()
                && first.editor.is_none()
                && self.active_run_for_task(tid).is_none()
                && self.task(tid).is_some_and(|t| {
                    !t.archived && t.project == first.input.project && first.input.id == tid
                }))
            .then_some(tid)
        })
    }

    pub fn ready_run(&self) -> Option<usize> {
        self.runs.iter().position(|r| {
            r.status == RunStatus::Queued
                && !self.runs.iter().any(|other| {
                    other.task_id == r.task_id && other.id < r.id && other.status.is_active()
                })
        })
    }

    pub fn start_next_run(&mut self) -> Result<Option<Run>, Failure> {
        // Promotion and run creation are committed in the same Store transaction.
        if self.ready_run().is_none()
            && let Some(tid) = self.ready_followup()
        {
            let queue = self.followups.get_mut(&tid).ok_or(Failure::Missing)?;
            let next = queue.items.remove(0);
            if queue.items.is_empty() {
                self.followups.remove(&tid);
            }
            self.submit_with_custom_project(next.input, true)?;
            let run = self.runs.last_mut().ok_or(Failure::Missing)?;
            run.progress.source_command = next.wire["sourceCommandId"].as_str().map(str::to_owned);
        }
        let Some(pos) = self.ready_run() else {
            return Ok(None);
        };
        let ts = now();
        let (run_id, task_id) = {
            let run = &mut self.runs[pos];
            run.status = RunStatus::Running;
            run.updated = ts;
            (run.id, run.task_id)
        };
        self.push_event(run_id, task_id, RunStatus::Running, ts, None)?;
        Ok(Some(self.runs[pos].clone()))
    }

    pub fn finish_run(
        &mut self,
        run_id: u64,
        succeeded: bool,
        error: Option<String>,
    ) -> Result<u64, Failure> {
        let pos = self
            .runs
            .iter()
            .position(|r| r.id == run_id)
            .ok_or(Failure::Missing)?;
        if self.runs[pos].status != RunStatus::Running {
            return Err(Failure::Invalid);
        }
        let ts = now();
        let status = if succeeded {
            RunStatus::Completed
        } else {
            RunStatus::Failed
        };
        let task_id = {
            let run = &mut self.runs[pos];
            run.status = status;
            run.updated = ts;
            run.error = error.clone();
            run.progress.continuation = serde_json::Value::Null;
            run.progress.revision += 1;
            run.task_id
        };
        if !succeeded && let Some(q) = self.followups.get_mut(&task_id) {
            q.hold = Some("error".into());
        }
        self.push_event(run_id, task_id, status, ts, error)?;
        Ok(task_id)
    }

    pub fn cancel_run(&mut self, run_id: u64) -> Result<u64, Failure> {
        let pos = self
            .runs
            .iter()
            .position(|r| r.id == run_id)
            .ok_or(Failure::Missing)?;
        let current = self.runs[pos].status;
        let task_id = self.runs[pos].task_id;
        if current == RunStatus::Cancelled {
            return Ok(task_id);
        }
        if current.is_terminal() {
            return Err(Failure::Invalid);
        }
        let ts = now();
        self.runs[pos].progress.pause = None;
        self.runs[pos].progress.continuation = serde_json::Value::Null;
        if let Some(q) = self.followups.get_mut(&task_id) {
            q.hold = Some("stopped".into());
        }
        self.runs[pos].status = RunStatus::Cancelled;
        self.runs[pos].updated = ts;
        self.push_event(run_id, task_id, RunStatus::Cancelled, ts, None)?;
        Ok(task_id)
    }

    pub fn suspend(&mut self, id: u64, reason: &str) -> Result<(), Failure> {
        let run = self
            .runs
            .iter_mut()
            .find(|r| r.id == id && r.status == RunStatus::Running)
            .ok_or(Failure::Invalid)?;
        run.status = RunStatus::Paused;
        run.progress.pause = Some(reason.into());
        run.progress.revision += 1;
        run.updated = now();
        let task = run.task_id;
        self.push_event(id, task, RunStatus::Paused, now(), Some(reason.into()))
            .map(|_| ())
    }

    pub fn recover_running_runs(&mut self) -> Result<usize, Failure> {
        let mut recovered = 0usize;
        let ts = now();
        let ids: Vec<(usize, u64, u64)> = self
            .runs
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r.status, RunStatus::Running | RunStatus::Queued))
            .map(|(i, r)| (i, r.id, r.task_id))
            .collect();
        for (idx, run_id, task_id) in ids {
            let run = &mut self.runs[idx];
            run.status = RunStatus::Paused;
            run.progress.revision += 1;
            run.progress.pause = Some(
                if run.progress.in_flight {
                    "unknown"
                } else {
                    "recovered"
                }
                .into(),
            );
            self.runs[idx].updated = ts;
            self.push_event(
                run_id,
                task_id,
                RunStatus::Paused,
                ts,
                Some("Recovered after restart".into()),
            )?;
            recovered += 1;
        }
        Ok(recovered)
    }

    pub fn append_assistant_message(
        &mut self,
        task_id: u64,
        provider: String,
        model: String,
        text: String,
        reasoning: Option<String>,
        usage: Option<TokenUsage>,
    ) -> Result<u64, Failure> {
        let task = self
            .tasks
            .iter_mut()
            .find(|t| t.id == task_id)
            .ok_or(Failure::Missing)?;
        let (mode, effort) = task
            .messages
            .last()
            .map_or((Mode::Code, Effort::Max), |m| (m.mode, m.effort));
        task.messages.push(Message {
            role: MessageRole::Assistant,
            model,
            provider,
            references: Vec::new(),
            effort,
            text,
            reasoning: reasoning.filter(|r| !r.trim().is_empty()),
            tool_name: None,
            tool_call_id: None,
            usage,
            mode,
            file: String::new(),
            created: now(),
        });
        Ok(task_id)
    }

    pub fn append_tool_message(
        &mut self,
        task_id: u64,
        tool_name: String,
        tool_call_id: String,
        output: String,
    ) -> Result<u64, Failure> {
        let task = self
            .tasks
            .iter_mut()
            .find(|t| t.id == task_id)
            .ok_or(Failure::Missing)?;
        let (mode, effort) = task
            .messages
            .last()
            .map_or((Mode::Code, Effort::Max), |m| (m.mode, m.effort));
        task.messages.push(Message {
            role: MessageRole::Tool,
            model: String::new(),
            provider: String::new(),
            references: Vec::new(),
            effort,
            text: output,
            reasoning: None,
            tool_name: Some(tool_name),
            tool_call_id: Some(tool_call_id),
            usage: None,
            mode,
            file: String::new(),
            created: now(),
        });
        Ok(task_id)
    }

    pub fn fork_task(&mut self, task_id: u64, up_to_index: Option<usize>) -> Result<u64, Failure> {
        let source = self
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .cloned()
            .ok_or(Failure::Missing)?;
        let next_id = self.tasks.iter().map(|t| t.id).max().unwrap_or(0) + 1;
        let messages = match up_to_index {
            Some(idx) => source
                .messages
                .into_iter()
                .take(idx.saturating_add(1))
                .collect(),
            None => source.messages,
        };
        let title = if source.title.starts_with("Fork of ") {
            source.title.clone()
        } else {
            format!("Fork of {}", source.title)
        };
        self.tasks.push(Task {
            id: next_id,
            title,
            project: source.project,
            pinned: false,
            archived: false,
            messages,
        });
        Ok(next_id)
    }

    pub fn total_usage(&self) -> TokenUsage {
        let mut total = TokenUsage::default();
        for task in &self.tasks {
            for msg in &task.messages {
                if let Some(u) = msg.usage {
                    total.input_tokens = total.input_tokens.saturating_add(u.input_tokens);
                    total.output_tokens = total.output_tokens.saturating_add(u.output_tokens);
                }
            }
        }
        total
    }
}

/// What had to be done to open a history that was damaged or missing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Recovery {
    /// The backup copy was readable. Otherwise the history starts empty.
    pub restored: bool,
    /// Name of the damaged file, kept in the same directory.
    pub kept: Option<String>,
}

enum Saved {
    Ready(Workspace, Vec<u8>),
    Damaged,
    Missing,
}

fn load(path: &Path) -> io::Result<Saved> {
    match fs::read(path) {
        Ok(bytes) => Ok(match serde_json::from_slice(&bytes) {
            Ok(data) => Saved::Ready(data, bytes),
            Err(_) => Saved::Damaged,
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Saved::Missing),
        Err(e) => Err(e),
    }
}

fn set_aside(path: &Path) -> io::Result<String> {
    let stamp = now();
    for attempt in 0..1000 {
        let name = format!("tasks.damaged-{stamp}-{attempt}.json");
        let target = path.with_file_name(&name);
        if !target.try_exists()? {
            fs::rename(path, target)?;
            return Ok(name);
        }
    }
    Err(io::Error::other("Cannot keep the damaged history"))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let written = (|| {
        let mut options = fs::File::options();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return written;
    }
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
    }
    Ok(())
}

pub struct Store {
    path: PathBuf,
    backup: PathBuf,
    data: Arc<Workspace>,
    recovery: Option<Recovery>,
    _lock: fs::File,
}

impl Store {
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("workspace.lock"))?;
        lock.try_lock()
            .map_err(|e| io::Error::other(format!("Cannot lock workspace: {e}")))?;
        let path = dir.join("tasks.json");
        let backup = dir.join("tasks.backup.json");
        let (mut data, recovery) = match load(&path)? {
            Saved::Ready(data, bytes) => {
                if fs::read(&backup).ok().as_deref() != Some(bytes.as_slice()) {
                    save_backup(&backup, &bytes);
                }
                (data, None)
            }
            saved => {
                let kept = match saved {
                    Saved::Damaged => Some(set_aside(&path)?),
                    _ => None,
                };
                match load(&backup)? {
                    Saved::Ready(data, bytes) => {
                        write_atomic(&path, &bytes)?;
                        let restored = true;
                        (data, Some(Recovery { restored, kept }))
                    }
                    other => {
                        let kept = match other {
                            Saved::Damaged => {
                                let name = set_aside(&backup)?;
                                kept.or(Some(name))
                            }
                            _ => kept,
                        };
                        let recovery = kept.map(|name| Recovery {
                            restored: false,
                            kept: Some(name),
                        });
                        (Workspace::default(), recovery)
                    }
                }
            }
        };
        // Keep the original and restored backup byte-identical until the
        // next successful mutation. On every open the worker sees only pauses.
        data.recover_running_runs()
            .map_err(|_| io::Error::other("Cannot recover agent runs"))?;
        if let Some(recovery) = &recovery {
            eprintln!("Task history was damaged or missing: {recovery:?}");
        }
        Ok(Self {
            path,
            backup,
            data: Arc::new(data),
            recovery,
            _lock: lock,
        })
    }

    pub fn snapshot(&self) -> Arc<Workspace> {
        Arc::clone(&self.data)
    }

    pub fn recovery(&self) -> Option<&Recovery> {
        self.recovery.as_ref()
    }

    pub fn dismiss_recovery(&mut self) {
        self.recovery = None;
    }

    pub fn update(
        &mut self,
        change: impl FnOnce(&mut Workspace) -> Result<u64, Failure>,
    ) -> Result<u64, Failure> {
        self.update_with(change)
    }

    pub fn update_with<T>(
        &mut self,
        change: impl FnOnce(&mut Workspace) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let mut next = (*self.data).clone();
        let result = change(&mut next)?;
        let bytes = serde_json::to_vec(&next).map_err(|_| Failure::Storage)?;
        write_atomic(&self.path, &bytes).map_err(|_| Failure::Storage)?;
        self.data = Arc::new(next);
        save_backup(&self.backup, &bytes);
        Ok(result)
    }
}

fn save_backup(path: &Path, bytes: &[u8]) {
    if let Err(e) = write_atomic(path, bytes) {
        eprintln!("Cannot update the task history backup: {e}");
    }
}
