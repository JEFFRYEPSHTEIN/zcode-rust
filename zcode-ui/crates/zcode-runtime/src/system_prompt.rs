use std::fs;
use std::path::Path;

use serde_json::Value;
use zcode_core::Mode;

const MAX_CUSTOM_PROMPT_CHARS: usize = 16_000;
const MAX_USER_INSTRUCTIONS_CHARS: usize = 8_000;

fn builtin_preset_text(preset_id: &str) -> Option<&'static str> {
    match preset_id {
        "coder" => Some(
            "Focus strictly on pragmatic software engineering: inspect relevant files first, make minimal and idiomatic diffs, preserve type safety, and verify changes with builds/tests before reporting.",
        ),
        "architect" => Some(
            "Think like a principal systems architect: analyze boundaries, invariants, data flow, failure modes, and trade-offs first; present a clear design before proposing or making code edits.",
        ),
        "reviewer" => Some(
            "Act as a rigorous code reviewer: prioritize correctness bugs, race conditions, security vulnerabilities, performance regressions, and missing edge-case tests with exact file paths and line numbers.",
        ),
        "researcher" => Some(
            "Act as a deep codebase and technical researcher: trace call chains thoroughly, cite exact files and line ranges, verify every claim against source code, and avoid modifying files unless explicitly asked.",
        ),
        "concise" => Some(
            "Respond with maximum brevity and signal density: lead with the outcome, list only concrete actions, commands, and file paths, and skip filler or preamble.",
        ),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect()
}

fn platform_shell_hint() -> &'static str {
    if cfg!(windows) {
        "OS: Windows (`run_command` runs in `cmd.exe /C`, NOT bash — use Windows commands or `powershell -NoProfile -Command ...`)."
    } else {
        "OS: Unix/Linux (`run_command` runs in `sh -c`)."
    }
}

const TOOL_EFFICIENCY_RULES: &str = "Efficiency rules: prefer built-in `list_dir`, `grep_search`, and `read_file` over `run_command` for inspecting files; batch independent read/search calls in a single turn instead of sending one tool call per request; if a command fails, inspect the error and adjust instead of retrying variations blindly.";

/// Builds the base system prompt for an agent run, honoring the user's selected
/// system prompt preset/custom prompt and delivery mode (`append` vs `replace`)
/// persisted in `state_dir/settings.json` plus optional `user-instructions.md`.
pub(super) fn build_agent_system_prompt(
    state_dir: &Path,
    workspace_root: &Path,
    mode: Mode,
) -> String {
    let shell_hint = platform_shell_hint();
    let base_prompt = format!(
        "You are ZCode, an autonomous coding & browser assistant running locally in Rust.\n\
         Workspace directory: {}\n\
         {shell_hint}\n\
         Mode: {} (Plan/Question modes are read-only).\n\
         You have real tools to read, write, edit, search files, execute shell commands, spawn parallel subagents (`invoke_subagents`), and control an embedded Chromium browser.\n\
         {TOOL_EFFICIENCY_RULES}\n\
         Be concise, verify edits, and explain results clearly in the user's language.",
        workspace_root.display(),
        mode.label()
    );

    let settings: Value = fs::read_to_string(state_dir.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);

    let preset_id = settings
        .get("agentSystemPromptPreset")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .trim();

    let delivery_mode = settings
        .get("agentSystemPromptMode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if preset_id == "custom" {
            "replace"
        } else {
            "append"
        });

    let selected_prompt: Option<String> = if preset_id == "custom" {
        let active_id = settings
            .get("agentActiveCustomPromptId")
            .and_then(Value::as_str)
            .unwrap_or("");
        settings
            .get("agentCustomSystemPrompts")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|item| item.get("id").and_then(Value::as_str) == Some(active_id))
                    .or_else(|| arr.first())
            })
            .and_then(|item| item.get("content").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_chars(s, MAX_CUSTOM_PROMPT_CHARS))
    } else {
        builtin_preset_text(preset_id).map(str::to_owned)
    };

    let mut prompt = match (delivery_mode, selected_prompt) {
        ("replace", Some(custom)) => format!(
            "{custom}\n\nWorkspace directory: {}\n{shell_hint}\nMode: {} (Plan/Question modes are read-only).\n{TOOL_EFFICIENCY_RULES}",
            workspace_root.display(),
            mode.label()
        ),
        (_, Some(extra)) => format!("{base_prompt}\n\n[Active System Prompt Preset: {preset_id}]\n{extra}"),
        (_, None) => base_prompt,
    };

    if let Ok(raw_instructions) = fs::read_to_string(state_dir.join("user-instructions.md")) {
        let trimmed = raw_instructions.trim();
        if !trimmed.is_empty() {
            prompt.push_str("\n\n[User Instructions]\n");
            prompt.push_str(&truncate_chars(trimmed, MAX_USER_INSTRUCTIONS_CHARS));
        }
    }

    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_preset_keeps_base_prompt_intact() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prompt = build_agent_system_prompt(dir.path(), dir.path(), Mode::Auto);
        assert!(prompt.contains("You are ZCode, an autonomous coding & browser assistant"));
        assert!(!prompt.contains("[Active System Prompt Preset:"));
    }

    #[test]
    fn builtin_preset_append_and_replace_modes_work() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("settings.json"),
            r#"{"agentSystemPromptPreset":"reviewer","agentSystemPromptMode":"append"}"#,
        )
        .expect("write append settings");
        let appended = build_agent_system_prompt(dir.path(), dir.path(), Mode::Auto);
        assert!(appended.contains("You are ZCode"));
        assert!(appended.contains("rigorous code reviewer"));

        fs::write(
            dir.path().join("settings.json"),
            r#"{"agentSystemPromptPreset":"architect","agentSystemPromptMode":"replace"}"#,
        )
        .expect("write replace settings");
        let replaced = build_agent_system_prompt(dir.path(), dir.path(), Mode::Plan);
        assert!(!replaced.contains("You are ZCode, an autonomous coding"));
        assert!(replaced.contains("principal systems architect"));
        assert!(replaced.contains("Workspace directory:"));
    }

    #[test]
    fn custom_preset_and_user_instructions_are_injected() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("settings.json"),
            r#"{
                "agentSystemPromptPreset": "custom",
                "agentActiveCustomPromptId": "p-rust",
                "agentCustomSystemPrompts": [
                    {"id":"p-other","name":"Other","content":"Ignore me"},
                    {"id":"p-rust","name":"Rust Lead","content":"Always write zero-unsafe Rust."}
                ]
            }"#,
        )
        .expect("write custom settings");
        fs::write(
            dir.path().join("user-instructions.md"),
            "Reply strictly in Russian.",
        )
        .expect("write user instructions");

        let prompt = build_agent_system_prompt(dir.path(), dir.path(), Mode::Auto);
        assert!(prompt.contains("Always write zero-unsafe Rust."));
        assert!(!prompt.contains("You are ZCode, an autonomous coding"));
        assert!(!prompt.contains("Ignore me"));
        assert!(prompt.contains("[User Instructions]"));
        assert!(prompt.contains("Reply strictly in Russian."));
    }
}
