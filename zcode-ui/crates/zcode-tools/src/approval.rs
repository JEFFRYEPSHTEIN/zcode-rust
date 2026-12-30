use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

/// Tools that mutate files, execute commands, or delete state.
const MUTATING_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_patch",
    "delete_file",
    "run_command",
    "bash",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[default]
    Ask,
    Auto,
    Plan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub run_id: u64,
    pub task_id: u64,
    pub tool_name: String,
    pub summary: String,
    pub preview_diff: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", content = "value", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSessionForTool(String),
    Deny(Option<String>),
}

impl ApprovalDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowSessionForTool(_))
    }
}

struct PendingEntry {
    request: ApprovalRequest,
    sender: oneshot::Sender<ApprovalDecision>,
}

/// Thread-safe interactive approval gate for mutating agent tools.
/// Uses a single lock for pending entries to avoid lock-ordering hazards.
#[derive(Clone)]
pub struct ApprovalGate {
    mode: Arc<RwLock<ApprovalMode>>,
    session_allowed_tools: Arc<RwLock<HashSet<String>>>,
    pending: Arc<Mutex<HashMap<String, PendingEntry>>>,
}

impl Default for ApprovalGate {
    fn default() -> Self {
        Self::new(ApprovalMode::Ask)
    }
}

impl ApprovalGate {
    pub fn new(initial_mode: ApprovalMode) -> Self {
        Self {
            mode: Arc::new(RwLock::new(initial_mode)),
            session_allowed_tools: Arc::new(RwLock::new(HashSet::new())),
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn mode(&self) -> ApprovalMode {
        match self.mode.read() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    pub fn set_mode(&self, mode: ApprovalMode) {
        match self.mode.write() {
            Ok(mut guard) => *guard = mode,
            Err(poisoned) => *poisoned.into_inner() = mode,
        }
    }

    pub fn clear_session_approvals(&self) {
        match self.session_allowed_tools.write() {
            Ok(mut guard) => guard.clear(),
            Err(poisoned) => poisoned.into_inner().clear(),
        }
    }

    pub fn is_tool_session_approved(&self, tool_name: &str) -> bool {
        match self.session_allowed_tools.read() {
            Ok(guard) => guard.contains(tool_name),
            Err(poisoned) => poisoned.into_inner().contains(tool_name),
        }
    }

    pub fn is_mutating_tool(tool_name: &str) -> bool {
        MUTATING_TOOLS.contains(&tool_name)
    }

    /// Snapshot of all pending approval requests (for UI polling or reconnect).
    pub fn pending_requests(&self) -> Vec<ApprovalRequest> {
        let guard = match self.pending.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.values().map(|e| e.request.clone()).collect()
    }

    /// Request approval using the gate's current default mode.
    pub async fn request(&self, req: ApprovalRequest, timeout: Duration) -> ApprovalDecision {
        self.request_with_mode(self.mode(), req, timeout).await
    }

    /// Request approval using an explicit per-run `ApprovalMode`.
    pub async fn request_with_mode(
        &self,
        mode: ApprovalMode,
        req: ApprovalRequest,
        timeout: Duration,
    ) -> ApprovalDecision {
        // In Plan mode, mutating tools are always blocked even if previously approved in session.
        if mode == ApprovalMode::Plan {
            if Self::is_mutating_tool(&req.tool_name) {
                return ApprovalDecision::Deny(Some(format!(
                    "Tool '{}' is mutating and blocked in Plan mode",
                    req.tool_name
                )));
            }
            return ApprovalDecision::AllowOnce;
        }

        // Read-only tools and Auto/session-approved tools proceed immediately.
        if mode == ApprovalMode::Auto
            || !Self::is_mutating_tool(&req.tool_name)
            || self.is_tool_session_approved(&req.tool_name)
        {
            return ApprovalDecision::AllowOnce;
        }

        let req_id = req.id.clone();
        let tool_name = req.tool_name.clone();
        let (tx, rx) = oneshot::channel::<ApprovalDecision>();

        {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(prev) = guard.insert(
                req_id.clone(),
                PendingEntry {
                    request: req,
                    sender: tx,
                },
            ) {
                let _ = prev.sender.send(ApprovalDecision::Deny(Some(
                    "Superseded by duplicate approval request ID".to_string(),
                )));
            }
        }

        let outcome = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(decision)) => decision,
            Ok(Err(_)) => ApprovalDecision::Deny(Some("Approval channel closed".to_string())),
            Err(_) => {
                self.remove_pending_entry(&req_id);
                ApprovalDecision::Deny(Some(format!(
                    "Approval request timed out after {timeout:?}"
                )))
            }
        };

        if let ApprovalDecision::AllowSessionForTool(approved_tool) = &outcome {
            let target_tool = if approved_tool.is_empty() {
                tool_name
            } else {
                approved_tool.clone()
            };
            self.record_session_tool(target_tool);
        }

        outcome
    }

    /// Called from HTTP handler `POST /api/runs/{id}/approve`.
    pub fn resolve(&self, request_id: &str, decision: ApprovalDecision) -> bool {
        let entry = {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.remove(request_id)
        };

        let Some(entry) = entry else {
            return false;
        };

        let normalized = match decision {
            ApprovalDecision::AllowSessionForTool(ref tool) => {
                let resolved_tool = if tool.is_empty() {
                    entry.request.tool_name.clone()
                } else {
                    tool.clone()
                };
                if !resolved_tool.is_empty() {
                    self.record_session_tool(resolved_tool.clone());
                }
                ApprovalDecision::AllowSessionForTool(resolved_tool)
            }
            other => other,
        };

        entry.sender.send(normalized).is_ok()
    }

    /// Denies all pending approval waiters belonging to a cancelled run.
    pub fn cancel_run(&self, run_id: u64) {
        let cancelled: Vec<oneshot::Sender<ApprovalDecision>> = {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let ids: Vec<String> = guard
                .iter()
                .filter(|(_, e)| e.request.run_id == run_id)
                .map(|(id, _)| id.clone())
                .collect();
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(entry) = guard.remove(&id) {
                    out.push(entry.sender);
                }
            }
            out
        };

        for tx in cancelled {
            let _ = tx.send(ApprovalDecision::Deny(Some(format!(
                "Run {run_id} was cancelled"
            ))));
        }
    }

    fn record_session_tool(&self, tool_name: String) {
        match self.session_allowed_tools.write() {
            Ok(mut guard) => {
                guard.insert(tool_name);
            }
            Err(poisoned) => {
                poisoned.into_inner().insert(tool_name);
            }
        }
    }

    fn remove_pending_entry(&self, request_id: &str) {
        let mut guard = match self.pending.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.remove(request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req(id: &str, run_id: u64, tool: &str) -> ApprovalRequest {
        ApprovalRequest {
            id: id.to_string(),
            run_id,
            task_id: 1,
            tool_name: tool.to_string(),
            summary: format!("Invoke {tool}"),
            preview_diff: Some("+hello\n-world".to_string()),
        }
    }

    #[tokio::test]
    async fn auto_mode_allows_immediately() {
        let gate = ApprovalGate::new(ApprovalMode::Auto);
        let decision = gate
            .request(sample_req("req-1", 10, "write_file"), Duration::from_secs(1))
            .await;
        assert_eq!(decision, ApprovalDecision::AllowOnce);
    }

    #[tokio::test]
    async fn plan_mode_blocks_mutating_and_allows_readonly() {
        let gate = ApprovalGate::new(ApprovalMode::Plan);

        for tool in ["write_file", "edit_file", "run_command", "bash", "delete_file"] {
            let decision = gate
                .request(sample_req("req-m", 10, tool), Duration::from_secs(1))
                .await;
            assert!(matches!(decision, ApprovalDecision::Deny(Some(_))));
        }

        let readonly = gate
            .request(sample_req("req-r", 10, "read_file"), Duration::from_secs(1))
            .await;
        assert_eq!(readonly, ApprovalDecision::AllowOnce);
    }

    #[tokio::test]
    async fn ask_mode_allows_readonly_without_blocking() {
        let gate = ApprovalGate::new(ApprovalMode::Ask);
        let decision = gate
            .request(sample_req("req-ro", 1, "read_file"), Duration::from_millis(50))
            .await;
        assert_eq!(decision, ApprovalDecision::AllowOnce);
        assert!(gate.pending_requests().is_empty());
    }

    #[tokio::test]
    async fn ask_mode_resolves_and_persists_session_tool_approval() {
        let gate = ApprovalGate::new(ApprovalMode::Ask);
        let gate_clone = gate.clone();

        let waiter = tokio::spawn(async move {
            gate_clone
                .request(sample_req("req-42", 7, "edit_file"), Duration::from_secs(5))
                .await
        });

        for _ in 0..50 {
            if !gate.pending_requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(gate.resolve(
            "req-42",
            ApprovalDecision::AllowSessionForTool("edit_file".to_string())
        ));
        assert!(!gate.resolve("req-42", ApprovalDecision::AllowOnce));

        let res = waiter.await;
        assert_eq!(
            res.ok(),
            Some(ApprovalDecision::AllowSessionForTool(
                "edit_file".to_string()
            ))
        );

        let second = gate
            .request(
                sample_req("req-43", 7, "edit_file"),
                Duration::from_millis(20),
            )
            .await;
        assert_eq!(second, ApprovalDecision::AllowOnce);
    }

    #[tokio::test]
    async fn ask_mode_timeout_denies_and_cleans_up() {
        let gate = ApprovalGate::new(ApprovalMode::Ask);
        let decision = gate
            .request(
                sample_req("req-timeout", 99, "run_command"),
                Duration::from_millis(40),
            )
            .await;
        assert!(matches!(decision, ApprovalDecision::Deny(Some(_))));
        assert!(gate.pending_requests().is_empty());
    }

    #[tokio::test]
    async fn cancel_run_denies_only_matching_run_requests() {
        let gate = ApprovalGate::new(ApprovalMode::Ask);
        let g1 = gate.clone();
        let g2 = gate.clone();

        let h1 = tokio::spawn(async move {
            g1.request(sample_req("r1", 100, "run_command"), Duration::from_secs(5))
                .await
        });
        let h2 = tokio::spawn(async move {
            g2.request(sample_req("r2", 200, "run_command"), Duration::from_secs(5))
                .await
        });

        for _ in 0..50 {
            if gate.pending_requests().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        gate.cancel_run(100);

        let d1 = h1.await;
        assert!(matches!(d1, Ok(ApprovalDecision::Deny(Some(_)))));

        assert!(gate.resolve("r2", ApprovalDecision::AllowOnce));
        let d2 = h2.await;
        assert_eq!(d2.ok(), Some(ApprovalDecision::AllowOnce));
    }
}
