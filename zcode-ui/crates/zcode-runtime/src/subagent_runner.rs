use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

const DEFAULT_MAX_OUTPUT_BYTES: usize = 32 * 1024;
const SUMMARY_PER_ITEM_MAX_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentProfile {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub max_steps: usize,
    pub max_output_bytes: usize,
}

impl SubagentProfile {
    pub fn is_tool_allowed(&self, tool_name: &str) -> bool {
        self.allowed_tools
            .iter()
            .any(|allowed| allowed == "*" || allowed == tool_name)
    }
}

pub fn builtin_profiles() -> Vec<SubagentProfile> {
    vec![
        SubagentProfile {
            name: "general-purpose".to_string(),
            description: "Универсальный субагент с полным доступом к инструментам для автономного выполнения подзадач.".to_string(),
            system_prompt: "Ты автономный субагент разработки. Выполни поставленную подзадачу полностью и верни краткий, структурированный отчёт с результатами и изменёнными файлами.".to_string(),
            allowed_tools: vec!["*".to_string()],
            model: None,
            max_steps: 16,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
        SubagentProfile {
            name: "Explore".to_string(),
            description: "Быстрый субагент для чтения и поиска по кодовой базе без внесения изменений.".to_string(),
            system_prompt: "Ты исследовательский субагент в режиме только чтения. Используй read_file, list_dir и grep_search, чтобы найти нужные символы, файлы и связи, и верни точную сводку с путями и номерами строк.".to_string(),
            allowed_tools: vec![
                "read_file".to_string(),
                "list_dir".to_string(),
                "grep_search".to_string(),
            ],
            model: None,
            max_steps: 12,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentTask {
    pub id: String,
    pub profile_name: String,
    pub role: String,
    pub prompt: String,
    pub model_override: Option<String>,
    pub parent_run_id: u64,
    pub task_id: u64,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl SubagentStatus {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentResult {
    pub id: String,
    pub role: String,
    pub profile_name: String,
    pub status: SubagentStatus,
    pub output: String,
    pub error: Option<String>,
    pub steps_used: usize,
    pub duration_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SubagentEvent {
    Started {
        id: String,
        role: String,
        profile_name: String,
        parent_run_id: u64,
        task_id: u64,
    },
    Finished {
        parent_run_id: u64,
        task_id: u64,
        result: SubagentResult,
    },
}

struct CancelInner {
    cancelled: AtomicBool,
    notify: Notify,
}

#[derive(Clone)]
pub struct CancellationFlag {
    inner: Arc<CancelInner>,
}

impl Default for CancellationFlag {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationFlag {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                notify: Notify::new(),
            }),
        }
    }

    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            self.inner.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
}

pub trait SubagentExecutor: Send + Sync + 'static {
    fn execute(
        &self,
        task: SubagentTask,
        profile: SubagentProfile,
        cancel: CancellationFlag,
    ) -> Pin<Box<dyn Future<Output = SubagentResult> + Send + '_>>;
}

type ActiveRunMap = HashMap<u64, HashMap<u64, CancellationFlag>>;

pub struct SubagentManager {
    semaphore: Arc<Semaphore>,
    executor: Arc<dyn SubagentExecutor>,
    profiles: Arc<RwLock<HashMap<String, SubagentProfile>>>,
    active_runs: Arc<Mutex<ActiveRunMap>>,
    active_counter: Arc<AtomicUsize>,
    next_handle_id: AtomicU64,
}

impl SubagentManager {
    pub fn new(max_concurrency: usize, executor: Arc<dyn SubagentExecutor>) -> Self {
        let concurrency = max_concurrency.max(1);
        let mut initial_profiles = HashMap::new();
        for profile in builtin_profiles() {
            initial_profiles.insert(profile.name.clone(), profile);
        }

        Self {
            semaphore: Arc::new(Semaphore::new(concurrency)),
            executor,
            profiles: Arc::new(RwLock::new(initial_profiles)),
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            active_counter: Arc::new(AtomicUsize::new(0)),
            next_handle_id: AtomicU64::new(1),
        }
    }

    pub fn register_profile(&self, profile: SubagentProfile) {
        let mut guard = match self.profiles.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.insert(profile.name.clone(), profile);
    }

    pub fn list_profiles(&self) -> Vec<SubagentProfile> {
        let guard = match self.profiles.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut list: Vec<SubagentProfile> = guard.values().cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    pub fn remove_profile(&self, name: &str) -> bool {
        let mut guard = match self.profiles.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(name).is_some()
    }

    pub fn active_count(&self) -> usize {
        self.active_counter.load(Ordering::SeqCst)
    }

    pub fn cancel_parent_run(&self, parent_run_id: u64) {
        let flags: Vec<CancellationFlag> = {
            let guard = match self.active_runs.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard
                .get(&parent_run_id)
                .map(|m| m.values().cloned().collect())
                .unwrap_or_default()
        };

        for flag in flags {
            flag.cancel();
        }
    }

    pub async fn spawn_batch(
        &self,
        tasks: Vec<SubagentTask>,
        on_event: Option<Arc<dyn Fn(SubagentEvent) + Send + Sync>>,
    ) -> Vec<SubagentResult> {
        let total = tasks.len();
        if total == 0 {
            return Vec::new();
        }

        let mut join_set: JoinSet<(usize, SubagentResult)> = JoinSet::new();
        let mut fallback_meta: Vec<(String, String, String)> = Vec::with_capacity(total);

        for (index, task) in tasks.into_iter().enumerate() {
            fallback_meta.push((
                task.id.clone(),
                task.role.clone(),
                task.profile_name.clone(),
            ));

            let profile_opt = self.get_profile(&task.profile_name);
            let semaphore = Arc::clone(&self.semaphore);
            let executor = Arc::clone(&self.executor);
            let active_runs = Arc::clone(&self.active_runs);
            let active_counter = Arc::clone(&self.active_counter);
            let handle_id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
            let callback = on_event.clone();

            let cancel = CancellationFlag::new();
            register_active_flag(&active_runs, task.parent_run_id, handle_id, cancel.clone());
            active_counter.fetch_add(1, Ordering::SeqCst);

            join_set.spawn(async move {
                let _guard = ActiveTaskGuard {
                    active_runs,
                    active_counter,
                    parent_run_id: task.parent_run_id,
                    handle_id,
                };

                let started_at = Instant::now();
                let parent_run_id = task.parent_run_id;
                let task_id = task.task_id;
                let sub_id = task.id.clone();
                let role = task.role.clone();
                let profile_name = task.profile_name.clone();

                let Some(profile) = profile_opt else {
                    let res = SubagentResult {
                        id: sub_id,
                        role,
                        profile_name: profile_name.clone(),
                        status: SubagentStatus::Failed,
                        output: String::new(),
                        error: Some(format!("Unknown subagent profile '{profile_name}'")),
                        steps_used: 0,
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        input_tokens: 0,
                        output_tokens: 0,
                    };
                    emit_event(
                        &callback,
                        SubagentEvent::Finished {
                            parent_run_id,
                            task_id,
                            result: res.clone(),
                        },
                    );
                    return (index, res);
                };

                let permit = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let res = make_terminal_result(
                            sub_id,
                            role,
                            profile_name,
                            SubagentStatus::Cancelled,
                            Some("Cancelled before execution started".to_string()),
                            started_at,
                        );
                        emit_event(
                            &callback,
                            SubagentEvent::Finished {
                                parent_run_id,
                                task_id,
                                result: res.clone(),
                            },
                        );
                        return (index, res);
                    }
                    acquired = semaphore.acquire_owned() => {
                        match acquired {
                            Ok(p) => p,
                            Err(_) => {
                                let res = make_terminal_result(
                                    sub_id,
                                    role,
                                    profile_name,
                                    SubagentStatus::Failed,
                                    Some("Subagent concurrency semaphore closed".to_string()),
                                    started_at,
                                );
                                emit_event(
                                    &callback,
                                    SubagentEvent::Finished {
                                        parent_run_id,
                                        task_id,
                                        result: res.clone(),
                                    },
                                );
                                return (index, res);
                            }
                        }
                    }
                };

                emit_event(
                    &callback,
                    SubagentEvent::Started {
                        id: sub_id.clone(),
                        role: role.clone(),
                        profile_name: profile_name.clone(),
                        parent_run_id,
                        task_id,
                    },
                );

                let timeout = task.timeout;
                let max_output_bytes = profile.max_output_bytes;
                let exec_fut = executor.execute(task, profile, cancel.clone());

                let mut result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        make_terminal_result(
                            sub_id,
                            role,
                            profile_name,
                            SubagentStatus::Cancelled,
                            Some("Subagent cancelled by parent run".to_string()),
                            started_at,
                        )
                    }
                    timed = tokio::time::timeout(timeout, exec_fut) => {
                        match timed {
                            Ok(res) => res,
                            Err(_) => {
                                cancel.cancel();
                                make_terminal_result(
                                    sub_id,
                                    role,
                                    profile_name,
                                    SubagentStatus::TimedOut,
                                    Some(format!("Subagent timed out after {timeout:?}")),
                                    started_at,
                                )
                            }
                        }
                    }
                };

                drop(permit);

                if result.duration_ms == 0 {
                    result.duration_ms = started_at.elapsed().as_millis() as u64;
                }
                if max_output_bytes > 0 && result.output.len() > max_output_bytes {
                    result.output = truncate_utf8_with_ellipsis(&result.output, max_output_bytes);
                }

                emit_event(
                    &callback,
                    SubagentEvent::Finished {
                        parent_run_id,
                        task_id,
                        result: result.clone(),
                    },
                );

                (index, result)
            });
        }

        let mut ordered: Vec<Option<SubagentResult>> = vec![None; total];
        while let Some(joined) = join_set.join_next().await {
            if let Ok((idx, res)) = joined {
                if idx < ordered.len() {
                    ordered[idx] = Some(res);
                }
            }
        }

        ordered
            .into_iter()
            .enumerate()
            .map(|(idx, opt)| match opt {
                Some(res) => res,
                None => {
                    let (id, role, profile_name) = fallback_meta
                        .get(idx)
                        .cloned()
                        .unwrap_or_else(|| {
                            (format!("subagent-{idx}"), String::new(), String::new())
                        });
                    SubagentResult {
                        id,
                        role,
                        profile_name,
                        status: SubagentStatus::Failed,
                        output: String::new(),
                        error: Some("Subagent task terminated unexpectedly".to_string()),
                        steps_used: 0,
                        duration_ms: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                    }
                }
            })
            .collect()
    }

    pub fn format_batch_summary(results: &[SubagentResult]) -> String {
        if results.is_empty() {
            return "No subagents were executed.".to_string();
        }

        let completed = results
            .iter()
            .filter(|r| r.status == SubagentStatus::Completed)
            .count();
        let failed = results.len().saturating_sub(completed);

        let mut out = format!(
            "Subagent batch summary: {completed}/{} completed ({failed} non-completed)\n",
            results.len()
        );

        for res in results {
            out.push_str(&format!(
                "\n--- [{}] role=\"{}\" profile=\"{}\" status={} steps={} duration={}ms tokens={}/{} ---\n",
                res.id,
                res.role,
                res.profile_name,
                res.status.as_label(),
                res.steps_used,
                res.duration_ms,
                res.input_tokens,
                res.output_tokens,
            ));

            if let Some(err) = &res.error {
                out.push_str(&format!("Error: {err}\n"));
            }

            let trimmed = res.output.trim();
            if !trimmed.is_empty() {
                let snippet = truncate_utf8_with_ellipsis(trimmed, SUMMARY_PER_ITEM_MAX_BYTES);
                out.push_str(&snippet);
                out.push('\n');
            }
        }

        out
    }

    fn get_profile(&self, name: &str) -> Option<SubagentProfile> {
        let guard = match self.profiles.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(name).cloned()
    }
}

struct ActiveTaskGuard {
    active_runs: Arc<Mutex<ActiveRunMap>>,
    active_counter: Arc<AtomicUsize>,
    parent_run_id: u64,
    handle_id: u64,
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        self.active_counter.fetch_sub(1, Ordering::SeqCst);
        let mut guard = match self.active_runs.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(run_map) = guard.get_mut(&self.parent_run_id) {
            run_map.remove(&self.handle_id);
            if run_map.is_empty() {
                guard.remove(&self.parent_run_id);
            }
        }
    }
}

fn register_active_flag(
    active_runs: &Arc<Mutex<ActiveRunMap>>,
    parent_run_id: u64,
    handle_id: u64,
    flag: CancellationFlag,
) {
    let mut guard = match active_runs.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard
        .entry(parent_run_id)
        .or_default()
        .insert(handle_id, flag);
}

fn emit_event(
    callback: &Option<Arc<dyn Fn(SubagentEvent) + Send + Sync>>,
    event: SubagentEvent,
) {
    if let Some(cb) = callback {
        cb(event);
    }
}

fn make_terminal_result(
    id: String,
    role: String,
    profile_name: String,
    status: SubagentStatus,
    error: Option<String>,
    started_at: Instant,
) -> SubagentResult {
    SubagentResult {
        id,
        role,
        profile_name,
        status,
        output: String::new(),
        error,
        steps_used: 0,
        duration_ms: started_at.elapsed().as_millis() as u64,
        input_tokens: 0,
        output_tokens: 0,
    }
}

fn truncate_utf8_with_ellipsis(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const SUFFIX: &str = "... [truncated]";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(SUFFIX);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockExecutor {
        delay_ms: u64,
        current_running: Arc<AtomicUsize>,
        peak_running: Arc<AtomicUsize>,
    }

    impl MockExecutor {
        fn new(delay_ms: u64) -> Self {
            Self {
                delay_ms,
                current_running: Arc::new(AtomicUsize::new(0)),
                peak_running: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl SubagentExecutor for MockExecutor {
        fn execute(
            &self,
            task: SubagentTask,
            profile: SubagentProfile,
            cancel: CancellationFlag,
        ) -> Pin<Box<dyn Future<Output = SubagentResult> + Send + '_>> {
            Box::pin(async move {
                let now_running = self.current_running.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_running.fetch_max(now_running, Ordering::SeqCst);

                let sleep_ms = if task.prompt.contains("SLOW") {
                    2_000
                } else {
                    self.delay_ms
                };

                let cancelled = tokio::select! {
                    _ = cancel.cancelled() => true,
                    _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => false,
                };

                self.current_running.fetch_sub(1, Ordering::SeqCst);

                if cancelled {
                    return SubagentResult {
                        id: task.id,
                        role: task.role,
                        profile_name: profile.name,
                        status: SubagentStatus::Cancelled,
                        output: String::new(),
                        error: Some("Cancelled inside executor".to_string()),
                        steps_used: 1,
                        duration_ms: 1,
                        input_tokens: 10,
                        output_tokens: 0,
                    };
                }

                SubagentResult {
                    id: task.id.clone(),
                    role: task.role,
                    profile_name: profile.name,
                    status: SubagentStatus::Completed,
                    output: format!("done:{}:{}", task.id, task.prompt),
                    error: None,
                    steps_used: 2,
                    duration_ms: sleep_ms,
                    input_tokens: 120,
                    output_tokens: 45,
                }
            })
        }
    }

    fn make_task(
        id: &str,
        profile: &str,
        prompt: &str,
        parent_run_id: u64,
        timeout_ms: u64,
    ) -> SubagentTask {
        SubagentTask {
            id: id.to_string(),
            profile_name: profile.to_string(),
            role: format!("worker-{id}"),
            prompt: prompt.to_string(),
            model_override: None,
            parent_run_id,
            task_id: 1,
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    #[test]
    fn builtin_and_custom_profiles_work() {
        let exec = Arc::new(MockExecutor::new(10));
        let manager = SubagentManager::new(4, exec);

        let profiles = manager.list_profiles();
        assert_eq!(profiles.len(), 2);

        let explore = profiles.iter().find(|p| p.name == "Explore");
        assert!(explore.is_some());
        if let Some(p) = explore {
            assert_eq!(p.max_steps, 12);
            assert!(p.is_tool_allowed("read_file"));
            assert!(p.is_tool_allowed("grep_search"));
            assert!(p.is_tool_allowed("list_dir"));
            assert!(!p.is_tool_allowed("write_file"));
        }

        let general = profiles.iter().find(|p| p.name == "general-purpose");
        assert!(general.is_some());
        if let Some(p) = general {
            assert_eq!(p.max_steps, 16);
            assert!(p.is_tool_allowed("bash"));
        }

        manager.register_profile(SubagentProfile {
            name: "reviewer".to_string(),
            description: "Code reviewer".to_string(),
            system_prompt: "Review PR".to_string(),
            allowed_tools: vec!["read_file".to_string()],
            model: Some("claude-4-sonnet".to_string()),
            max_steps: 6,
            max_output_bytes: 4096,
        });
        assert_eq!(manager.list_profiles().len(), 3);
        assert!(manager.remove_profile("reviewer"));
        assert!(!manager.remove_profile("reviewer"));
    }

    #[tokio::test]
    async fn spawn_batch_respects_max_concurrency_and_preserves_order() {
        let exec = Arc::new(MockExecutor::new(45));
        let peak_ref = Arc::clone(&exec.peak_running);
        let manager = SubagentManager::new(2, exec);

        let events = Arc::new(Mutex::new(Vec::<SubagentEvent>::new()));
        let events_clone = Arc::clone(&events);
        let on_event: Arc<dyn Fn(SubagentEvent) + Send + Sync> = Arc::new(move |ev| {
            if let Ok(mut g) = events_clone.lock() {
                g.push(ev);
            }
        });

        let tasks: Vec<SubagentTask> = (0..6)
            .map(|i| make_task(&format!("t-{i}"), "Explore", &format!("job-{i}"), 10, 2_000))
            .collect();

        let results = manager.spawn_batch(tasks, Some(on_event)).await;

        assert_eq!(results.len(), 6);
        assert_eq!(manager.active_count(), 0);
        assert!(peak_ref.load(Ordering::SeqCst) <= 2);
        assert_eq!(peak_ref.load(Ordering::SeqCst), 2);

        for (i, res) in results.iter().enumerate() {
            assert_eq!(res.id, format!("t-{i}"));
            assert_eq!(res.status, SubagentStatus::Completed);
            assert_eq!(res.output, format!("done:t-{i}:job-{i}"));
        }

        let captured_events = events.lock().map(|g| g.len()).unwrap_or(0);
        assert_eq!(captured_events, 12);
    }

    #[tokio::test]
    async fn individual_timeout_does_not_fail_other_tasks_in_batch() {
        let exec = Arc::new(MockExecutor::new(30));
        let manager = SubagentManager::new(4, exec);

        let tasks = vec![
            make_task("fast-1", "general-purpose", "quick", 20, 1_000),
            make_task("slow-2", "general-purpose", "SLOW task", 20, 60),
            make_task("fast-3", "Explore", "quick", 20, 1_000),
        ];

        let results = manager.spawn_batch(tasks, None).await;
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].status, SubagentStatus::Completed);
        assert_eq!(results[1].status, SubagentStatus::TimedOut);
        assert!(results[1].error.is_some());
        assert_eq!(results[2].status, SubagentStatus::Completed);
    }

    #[tokio::test]
    async fn cancel_parent_run_only_cancels_matching_run() {
        let exec = Arc::new(MockExecutor::new(150));
        let manager = Arc::new(SubagentManager::new(4, exec));

        let m1 = Arc::clone(&manager);
        let run_100 = tokio::spawn(async move {
            m1.spawn_batch(
                vec![
                    make_task("r100-a", "Explore", "SLOW", 100, 5_000),
                    make_task("r100-b", "Explore", "SLOW", 100, 5_000),
                ],
                None,
            )
            .await
        });

        let m2 = Arc::clone(&manager);
        let run_200 = tokio::spawn(async move {
            m2.spawn_batch(
                vec![make_task("r200-a", "general-purpose", "normal", 200, 5_000)],
                None,
            )
            .await
        });

        for _ in 0..50 {
            if manager.active_count() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        manager.cancel_parent_run(100);

        let res_100 = run_100.await.unwrap_or_default();
        let res_200 = run_200.await.unwrap_or_default();

        assert_eq!(res_100.len(), 2);
        assert!(res_100.iter().all(|r| r.status == SubagentStatus::Cancelled));

        assert_eq!(res_200.len(), 1);
        assert_eq!(res_200[0].status, SubagentStatus::Completed);
        assert_eq!(manager.active_count(), 0);
    }

    #[test]
    fn format_batch_summary_truncates_long_output_and_reports_counts() {
        let huge_output = "A".repeat(SUMMARY_PER_ITEM_MAX_BYTES + 500);
        let results = vec![
            SubagentResult {
                id: "s1".to_string(),
                role: "explorer".to_string(),
                profile_name: "Explore".to_string(),
                status: SubagentStatus::Completed,
                output: huge_output,
                error: None,
                steps_used: 3,
                duration_ms: 210,
                input_tokens: 500,
                output_tokens: 120,
            },
            SubagentResult {
                id: "s2".to_string(),
                role: "editor".to_string(),
                profile_name: "general-purpose".to_string(),
                status: SubagentStatus::TimedOut,
                output: String::new(),
                error: Some("Timed out after 5s".to_string()),
                steps_used: 4,
                duration_ms: 5000,
                input_tokens: 900,
                output_tokens: 50,
            },
        ];

        let summary = SubagentManager::format_batch_summary(&results);
        assert!(summary.contains("1/2 completed (1 non-completed)"));
        assert!(summary.contains("[s1]"));
        assert!(summary.contains("[s2]"));
        assert!(summary.contains("Error: Timed out after 5s"));
        assert!(summary.contains("... [truncated]"));
    }
}
