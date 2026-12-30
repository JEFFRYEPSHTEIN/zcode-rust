//! Structured JSONL logger for agent runs, LLM usage, tools, failovers, hooks, and subagents.
//!
//! Writes compact one-line JSON records to `<state_dir>/agent.jsonl` with:
//! - Automatic rotation at 5 MB (`agent.jsonl` -> `agent.jsonl.1`, max ~10 MB on disk)
//! - Secret redaction (`sk-...`, `Bearer ...`, `api_key=...`) and UTF-8-safe preview truncation
//! - Zero logging of high-frequency per-token `TextDelta` / `ReasoningDelta` frames
//! - Tail reader with filtering by `task_id`, `run_id`, and event `kind` for `GET /api/agent/logs`

use crate::StreamEvent;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub const AGENT_LOG_FILE: &str = "agent.jsonl";
const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024;
const MAX_PREVIEW_CHARS: usize = 320;

pub struct AgentLog {
    path: PathBuf,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl AgentLog {
    pub fn new(state_dir: PathBuf) -> Self {
        Self::with_max_bytes(state_dir, DEFAULT_MAX_BYTES)
    }

    pub fn with_max_bytes(state_dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            path: state_dir.join(AGENT_LOG_FILE),
            max_bytes: max_bytes.max(1024),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record_run_start(
        &self,
        run_id: u64,
        task_id: u64,
        provider: &str,
        model: &str,
        mode: &str,
        workspace: &Path,
    ) {
        self.write_record(&json!({
            "ts": now_ms(),
            "kind": "run_start",
            "run_id": run_id,
            "task_id": task_id,
            "provider": provider,
            "model": model,
            "mode": mode,
            "workspace": workspace.display().to_string(),
        }));
    }

    pub fn record_stream_event(&self, ev: &StreamEvent) {
        let record = match ev {
            StreamEvent::TextDelta { .. } | StreamEvent::ReasoningDelta { .. } => return,
            StreamEvent::RunStatus {
                run_id,
                task_id,
                status,
                detail,
            } => json!({
                "ts": now_ms(),
                "kind": "run_status",
                "run_id": run_id,
                "task_id": task_id,
                "status": format!("{status:?}").to_ascii_lowercase(),
                "detail": detail.as_deref().map(|d| redact_and_truncate(d, MAX_PREVIEW_CHARS)),
            }),
            StreamEvent::ToolStart {
                run_id,
                task_id,
                tool,
                call_id,
            } => json!({
                "ts": now_ms(),
                "kind": "tool_start",
                "run_id": run_id,
                "task_id": task_id,
                "tool": tool,
                "call_id": call_id,
            }),
            StreamEvent::ToolResult {
                run_id,
                task_id,
                tool,
                call_id,
                ok,
                preview,
            } => json!({
                "ts": now_ms(),
                "kind": "tool_result",
                "run_id": run_id,
                "task_id": task_id,
                "tool": tool,
                "call_id": call_id,
                "ok": ok,
                "preview": redact_and_truncate(preview, MAX_PREVIEW_CHARS),
            }),
            StreamEvent::Usage {
                run_id,
                task_id,
                usage,
            } => json!({
                "ts": now_ms(),
                "kind": "usage",
                "run_id": run_id,
                "task_id": task_id,
                "input_tokens": usage.input_tokens,
                "output_tokens": usage.output_tokens,
                "total_tokens": usage.input_tokens.saturating_add(usage.output_tokens),
            }),
            StreamEvent::ProviderFailover {
                run_id,
                task_id,
                from_provider,
                to_provider,
                model,
                reason,
            } => json!({
                "ts": now_ms(),
                "kind": "provider_failover",
                "run_id": run_id,
                "task_id": task_id,
                "from_provider": from_provider,
                "to_provider": to_provider,
                "model": model,
                "reason": redact_and_truncate(reason, MAX_PREVIEW_CHARS),
            }),
            StreamEvent::HookResult {
                run_id,
                task_id,
                event,
                hook_id,
                blocked,
                exit_code,
                stderr,
            } => json!({
                "ts": now_ms(),
                "kind": "hook_result",
                "run_id": run_id,
                "task_id": task_id,
                "event": event,
                "hook_id": hook_id,
                "blocked": blocked,
                "exit_code": exit_code,
                "stderr": redact_and_truncate(stderr, MAX_PREVIEW_CHARS),
            }),
            StreamEvent::ApprovalRequired {
                run_id,
                task_id,
                request_id,
                tool,
                summary,
                ..
            } => json!({
                "ts": now_ms(),
                "kind": "approval_required",
                "run_id": run_id,
                "task_id": task_id,
                "request_id": request_id,
                "tool": tool,
                "summary": redact_and_truncate(summary, MAX_PREVIEW_CHARS),
            }),
            StreamEvent::ApprovalResolved {
                run_id,
                task_id,
                request_id,
                allowed,
            } => json!({
                "ts": now_ms(),
                "kind": "approval_resolved",
                "run_id": run_id,
                "task_id": task_id,
                "request_id": request_id,
                "allowed": allowed,
            }),
            StreamEvent::CheckpointCreated {
                run_id,
                task_id,
                checkpoint_id,
                path,
            } => json!({
                "ts": now_ms(),
                "kind": "checkpoint",
                "run_id": run_id,
                "task_id": task_id,
                "checkpoint_id": checkpoint_id,
                "path": path,
            }),
            StreamEvent::Subagent {
                run_id,
                task_id,
                event,
            } => json!({
                "ts": now_ms(),
                "kind": "subagent",
                "run_id": run_id,
                "task_id": task_id,
                "event": event,
            }),
            StreamEvent::PhaseBoundary { run_id, task_id } => json!({
                "ts": now_ms(),
                "kind": "phase_boundary",
                "run_id": run_id,
                "task_id": task_id,
            }),
            StreamEvent::AttemptReset {
                run_id,
                task_id,
                text_bytes,
                reasoning_bytes,
            } => json!({
                "ts": now_ms(),
                "kind": "attempt_reset",
                "run_id": run_id,
                "task_id": task_id,
                "text_bytes": text_bytes,
                "reasoning_bytes": reasoning_bytes,
            }),
        };
        self.write_record(&record);
    }

    pub fn write_record(&self, record: &Value) {
        let Ok(mut line) = serde_json::to_string(record) else {
            return;
        };
        line.push('\n');

        let Ok(_guard) = self.lock.lock() else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len().saturating_add(line.len() as u64) > self.max_bytes {
                let rotated = self.path.with_extension("jsonl.1");
                let _ = fs::remove_file(&rotated);
                let _ = fs::rename(&self.path, &rotated);
            }
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }

    pub fn read_tail(
        state_dir: &Path,
        tail: usize,
        task_id: Option<u64>,
        run_id: Option<u64>,
        kind: Option<&str>,
    ) -> Vec<Value> {
        let path = state_dir.join(AGENT_LOG_FILE);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        let limit = tail.clamp(1, 1000);
        let mut matched: Vec<Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| {
                if let Some(tid) = task_id {
                    if v.get("task_id").and_then(Value::as_u64) != Some(tid) {
                        return false;
                    }
                }
                if let Some(rid) = run_id {
                    if v.get("run_id").and_then(Value::as_u64) != Some(rid) {
                        return false;
                    }
                }
                if let Some(k) = kind.filter(|s| !s.trim().is_empty()) {
                    if v.get("kind").and_then(Value::as_str) != Some(k) {
                        return false;
                    }
                }
                true
            })
            .collect();

        if matched.len() > limit {
            matched.drain(0..(matched.len() - limit));
        }
        matched
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn redact_and_truncate(input: &str, max_chars: usize) -> String {
    let mut sanitized = String::with_capacity(input.len().min(max_chars + 16));
    let mut chars_written = 0usize;
    for token in input.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let masked = if lower.starts_with("sk-")
            || lower.starts_with("ghp_")
            || lower.starts_with("gho_")
            || lower.starts_with("bearer")
            || lower.contains("api_key=")
            || lower.contains("apikey=")
            || lower.contains("token=")
        {
            "[REDACTED]"
        } else {
            token
        };
        if chars_written > 0 {
            if chars_written + 1 >= max_chars {
                sanitized.push('…');
                break;
            }
            sanitized.push(' ');
            chars_written += 1;
        }
        let mlen = masked.chars().count();
        if chars_written + mlen > max_chars {
            let take = max_chars.saturating_sub(chars_written + 1);
            sanitized.extend(masked.chars().take(take));
            sanitized.push('…');
            break;
        }
        sanitized.push_str(masked);
        chars_written += mlen;
    }
    sanitized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_redacted_jsonl_filters_and_rotates_at_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = AgentLog::with_max_bytes(dir.path().to_path_buf(), 1200);

        log.record_run_start(10, 1, "openrouter", "hy4.1-flash", "Auto", dir.path());
        log.record_stream_event(&StreamEvent::TextDelta {
            run_id: 10,
            task_id: 1,
            delta: "ignored delta".into(),
        });
        log.record_stream_event(&StreamEvent::ToolResult {
            run_id: 10,
            task_id: 1,
            tool: "run_command".into(),
            call_id: "c1".into(),
            ok: false,
            preview: "failed auth sk-or-v1-secret1234567890 api_key=abc".into(),
        });

        let entries = AgentLog::read_tail(dir.path(), 50, Some(1), Some(10), None);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["kind"], "run_start");
        assert_eq!(entries[1]["kind"], "tool_result");
        let preview = entries[1]["preview"].as_str().unwrap_or("");
        assert!(!preview.contains("secret1234567890"));
        assert!(preview.contains("[REDACTED]"));

        // Trigger rotation (> 1200 bytes)
        for i in 0..25 {
            log.record_stream_event(&StreamEvent::ToolStart {
                run_id: 20 + i,
                task_id: 2,
                tool: "read_file".into(),
                call_id: format!("call-{i}"),
            });
        }
        assert!(dir.path().join("agent.jsonl.1").is_file());
        let only_task2 = AgentLog::read_tail(dir.path(), 5, Some(2), None, Some("tool_start"));
        assert_eq!(only_task2.len(), 5);
    }
}
