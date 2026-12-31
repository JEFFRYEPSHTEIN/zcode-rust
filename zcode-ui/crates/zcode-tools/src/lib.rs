#![forbid(unsafe_code)]

pub mod mcp_client;

pub mod diff_edit;

pub mod capabilities_store;

pub mod approval;
pub mod remote_exec;

use serde_json::{Value, json};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;
use zcode_browser::BrowserController;
use zcode_core::{Mode, now};
use zcode_llm::ToolDefinition;

/// A GUI host has no parent console. Prevent Windows from allocating one
/// before the child starts, while preserving pipes and explicit GUI launches.
pub fn background_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let cmd = Command::new(program);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = cmd;
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    cmd
}

const MAX_READ_BYTES: usize = 256 * 1024;
const MAX_CMD_OUTPUT: usize = 32 * 1024;

#[derive(Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
    pub state_dir: PathBuf,
    pub mode: Mode,
    pub browser: BrowserController,
}

#[derive(Clone, Debug)]
pub struct ToolExecution {
    pub ok: bool,
    pub output: String,
}

impl ToolExecution {
    fn ok(output: impl Into<String>) -> Self {
        Self {
            ok: true,
            output: output.into(),
        }
    }
    fn err(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
        }
    }
}

pub fn all_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "read_file".into(),
            description: "Read a UTF-8 text file inside the project workspace. Optionally pass 1-based start_line and end_line.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside the project" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "write_file".into(),
            description: "Create or overwrite a text file inside the project workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        },
        ToolDefinition {
            name: "edit_file".into(),
            description: "Replace old_text with new_text in a project file using exact or indentation-tolerant matching.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string" },
                    "new_text": { "type": "string" },
                    "replace_all": { "type": "boolean" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        },
        ToolDefinition {
            name: "list_dir".into(),
            description: "List files and directories inside the project workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative directory path (default '.')" },
                    "max_depth": { "type": "integer", "minimum": 1, "maximum": 5 }
                }
            }),
        },
        ToolDefinition {
            name: "grep_search".into(),
            description: "Search for a case-insensitive substring across text files in the project workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "path": { "type": "string" },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 200 }
                },
                "required": ["query"]
            }),
        },
        ToolDefinition {
            name: "run_command".into(),
            description: if cfg!(windows) {
                "Execute a Windows cmd.exe command inside the project workspace (NOT bash — use Windows syntax or `powershell -NoProfile -Command ...`; prefer read_file/list_dir/grep_search for file inspection).".into()
            } else {
                "Execute a shell (`sh -c`) command inside the project workspace and capture stdout/stderr (prefer read_file/list_dir/grep_search for file inspection).".into()
            },
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 120 }
                },
                "required": ["command"]
            }),
        },
        ToolDefinition {
            name: "browser_navigate".into(),
            description: "Open a URL in the embedded Chromium browser and return the page title, text excerpt, and interactive elements.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" }
                },
                "required": ["url"]
            }),
        },
        ToolDefinition {
            name: "browser_snapshot".into(),
            description: "Capture current DOM text and interactive elements from the embedded browser.".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        },
        ToolDefinition {
            name: "browser_screenshot".into(),
            description: "Capture a PNG screenshot of the current browser page.".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        },
        ToolDefinition {
            name: "browser_click".into(),
            description: "Click an element by CSS selector in the embedded browser.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "selector": { "type": "string" } },
                "required": ["selector"]
            }),
        },
        ToolDefinition {
            name: "browser_type".into(),
            description: "Type text into an input element by CSS selector in the embedded browser.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "selector": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["selector", "text"]
            }),
        },
        ToolDefinition {
            name: "browser_eval".into(),
            description: "Evaluate a JavaScript expression in the embedded browser page.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "expression": { "type": "string" } },
                "required": ["expression"]
            }),
        },
        ToolDefinition {
            name: "browser_batch".into(),
            description: "Execute a sequence of 1–16 browser actions in one round-trip (sequential, stops on first error; cannot be nested). Supported action names: browser_navigate, browser_click, browser_type, browser_eval, browser_snapshot, browser_screenshot, browser_wait ({ms: 50..5000}).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 16,
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "input": { "type": "object" }
                            },
                            "required": ["name"]
                        }
                    }
                },
                "required": ["actions"]
            }),
        },
    ]
}

fn is_read_only(mode: Mode) -> bool {
    matches!(mode, Mode::Plan | Mode::Question)
}

fn safe_resolve(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let rel = Path::new(relative.trim());
    if rel.is_absolute() {
        return Err("Absolute paths are not allowed; use a path relative to project root".into());
    }
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("Path traversal outside workspace root is not allowed".into());
            }
        }
    }
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("Invalid workspace root: {e}"))?;
    let target = root_canon.join(clean);
    if target.exists() {
        let canon = target
            .canonicalize()
            .map_err(|e| format!("Cannot resolve path: {e}"))?;
        if !canon.starts_with(&root_canon) {
            return Err("Path resolves outside workspace root".into());
        }
        return Ok(canon);
    }
    Ok(target)
}

pub fn fuzzy_replace(
    content: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> Result<(String, &'static str), String> {
    if old_text.is_empty() {
        return Err("old_text must not be empty".into());
    }
    let norm = content.replace("\r\n", "\n");
    let needle = old_text.replace("\r\n", "\n");
    let replacement = new_text.replace("\r\n", "\n");

    // 1. Exact match
    let matches: Vec<(usize, usize)> = norm
        .match_indices(&needle)
        .map(|(s, m)| (s, s + m.len()))
        .collect();
    if !matches.is_empty() {
        if replace_all {
            return Ok((norm.replace(&needle, &replacement), "exact_all"));
        }
        if matches.len() > 1 {
            return Err(format!(
                "Ambiguous match: old_text appears {} times; pass more context or replace_all=true",
                matches.len()
            ));
        }
        let (s, e) = matches[0];
        let mut out = String::with_capacity(norm.len() + replacement.len());
        out.push_str(&norm[..s]);
        out.push_str(&replacement);
        out.push_str(&norm[e..]);
        return Ok((out, "exact"));
    }

    // 2. Line-trimmed match
    let src_lines: Vec<&str> = norm.split('\n').collect();
    let pat_lines: Vec<&str> = needle.split('\n').collect();
    if pat_lines.len() <= src_lines.len() {
        let mut found = Vec::new();
        for start in 0..=(src_lines.len() - pat_lines.len()) {
            let matched = pat_lines
                .iter()
                .enumerate()
                .all(|(i, p)| src_lines[start + i].trim() == p.trim());
            if matched {
                found.push(start);
            }
        }
        if found.len() == 1 {
            let start = found[0];
            let mut out_lines: Vec<String> = Vec::with_capacity(src_lines.len());
            out_lines.extend(src_lines[..start].iter().map(|s| (*s).to_string()));
            out_lines.push(replacement);
            out_lines.extend(
                src_lines[start + pat_lines.len()..]
                    .iter()
                    .map(|s| (*s).to_string()),
            );
            return Ok((out_lines.join("\n"), "line_trimmed"));
        } else if found.len() > 1 {
            return Err(format!(
                "Ambiguous line-trimmed match ({} occurrences)",
                found.len()
            ));
        }
    }

    Err("old_text was not found in file".into())
}

pub async fn execute_tool(ctx: &ToolContext, name: &str, raw_args: &str) -> ToolExecution {
    let args: Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(e) => return ToolExecution::err(format!("Invalid JSON arguments for {name}: {e}")),
    };

    match name {
        "read_file" => tool_read_file(ctx, &args),
        "write_file" => tool_write_file(ctx, &args),
        "edit_file" => tool_edit_file(ctx, &args),
        "list_dir" => tool_list_dir(ctx, &args),
        "grep_search" => tool_grep_search(ctx, &args),
        "run_command" => tool_run_command(ctx, &args).await,
        "browser_navigate" => tool_browser_navigate(ctx, &args).await,
        "browser_snapshot" => tool_browser_snapshot(ctx).await,
        "browser_screenshot" => tool_browser_screenshot(ctx).await,
        "browser_click" => tool_browser_click(ctx, &args).await,
        "browser_type" => tool_browser_type(ctx, &args).await,
        "browser_eval" => tool_browser_eval(ctx, &args).await,
        "browser_batch" => tool_browser_batch(ctx, &args).await,
        _ => ToolExecution::err(format!("Unknown tool: {name}")),
    }
}

fn tool_read_file(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'path'");
    };
    let resolved = match safe_resolve(&ctx.workspace_root, path) {
        Ok(p) => p,
        Err(e) => return ToolExecution::err(e),
    };
    let bytes = match fs::read(&resolved) {
        Ok(b) => b,
        Err(e) => return ToolExecution::err(format!("Failed to read {path}: {e}")),
    };
    if bytes.len() > MAX_READ_BYTES {
        return ToolExecution::err(format!(
            "File too large ({} bytes > limit {} bytes)",
            bytes.len(),
            MAX_READ_BYTES
        ));
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return ToolExecution::err("File is not valid UTF-8 text");
    };
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(total.min(start + 299))
        .min(total);
    if start > total && total > 0 {
        return ToolExecution::ok(format!("File {path} has only {total} lines."));
    }
    let mut out = format!("File: {path} (lines {start}-{end} of {total})\n");
    for idx in start..=end {
        if let Some(line) = lines.get(idx - 1) {
            out.push_str(&format!("{idx:4}: {line}\n"));
        }
    }
    ToolExecution::ok(out)
}

fn tool_write_file(ctx: &ToolContext, args: &Value) -> ToolExecution {
    if is_read_only(ctx.mode) {
        return ToolExecution::err(
            "Write blocked: current mode is read-only (Plan/Question). Switch to Code/Auto mode.",
        );
    }
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'path'");
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'content'");
    };
    let resolved = match safe_resolve(&ctx.workspace_root, path) {
        Ok(p) => p,
        Err(e) => return ToolExecution::err(e),
    };
    if let Some(parent) = resolved.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return ToolExecution::err(format!("Cannot create parent dirs: {e}"));
    }
    match fs::write(&resolved, content.as_bytes()) {
        Ok(()) => ToolExecution::ok(format!(
            "Wrote {} bytes ({} lines) to {path}",
            content.len(),
            content.lines().count()
        )),
        Err(e) => ToolExecution::err(format!("Failed to write {path}: {e}")),
    }
}

fn tool_edit_file(ctx: &ToolContext, args: &Value) -> ToolExecution {
    if is_read_only(ctx.mode) {
        return ToolExecution::err(
            "Edit blocked: current mode is read-only (Plan/Question). Switch to Code/Auto mode.",
        );
    }
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'path'");
    };
    let Some(old_text) = args.get("old_text").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'old_text'");
    };
    let Some(new_text) = args.get("new_text").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'new_text'");
    };
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let resolved = match safe_resolve(&ctx.workspace_root, path) {
        Ok(p) => p,
        Err(e) => return ToolExecution::err(e),
    };
    let current = match fs::read_to_string(&resolved) {
        Ok(s) => s,
        Err(e) => return ToolExecution::err(format!("Cannot read {path}: {e}")),
    };
    match fuzzy_replace(&current, old_text, new_text, replace_all) {
        Ok((updated, strategy)) => match fs::write(&resolved, updated.as_bytes()) {
            Ok(()) => ToolExecution::ok(format!("Edited {path} (strategy: {strategy})")),
            Err(e) => ToolExecution::err(format!("Failed to write {path}: {e}")),
        },
        Err(e) => ToolExecution::err(e),
    }
}

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | ".state" | ".toolchain" | "dist"
    )
}

fn walk_list(root: &Path, dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<String>) {
    if depth > max_depth || out.len() >= 200 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.filter_map(Result::ok).collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        if out.len() >= 200 {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if path.is_dir() {
            if should_skip_dir(&name) {
                continue;
            }
            out.push(format!("{rel}/"));
            walk_list(root, &path, depth + 1, max_depth, out);
        } else {
            out.push(rel);
        }
    }
}

fn tool_list_dir(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(2)
        .clamp(1, 5) as usize;
    let resolved = match safe_resolve(&ctx.workspace_root, rel) {
        Ok(p) => p,
        Err(e) => return ToolExecution::err(e),
    };
    let root_canon = ctx
        .workspace_root
        .canonicalize()
        .unwrap_or_else(|_| ctx.workspace_root.clone());
    let mut out = Vec::new();
    walk_list(&root_canon, &resolved, 1, max_depth, &mut out);
    ToolExecution::ok(if out.is_empty() {
        "(empty directory)".into()
    } else {
        out.join("\n")
    })
}

fn walk_grep(root: &Path, dir: &Path, needle: &str, max_results: usize, out: &mut Vec<String>) {
    if out.len() >= max_results {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if out.len() >= max_results {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if path.is_dir() {
            if !should_skip_dir(&name) {
                walk_grep(root, &path, needle, max_results, out);
            }
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > MAX_READ_BYTES as u64 {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        for (i, line) in text.lines().enumerate() {
            if out.len() >= max_results {
                break;
            }
            if line.to_lowercase().contains(needle) {
                let snippet: String = line.trim().chars().take(160).collect();
                out.push(format!("{rel}:{}: {snippet}", i + 1));
            }
        }
    }
}

fn tool_grep_search(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let Some(query) = args.get("query").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'query'");
    };
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return ToolExecution::err("Query must not be empty");
    }
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    let resolved = match safe_resolve(&ctx.workspace_root, rel) {
        Ok(p) => p,
        Err(e) => return ToolExecution::err(e),
    };
    let root_canon = ctx
        .workspace_root
        .canonicalize()
        .unwrap_or_else(|_| ctx.workspace_root.clone());
    let mut out = Vec::new();
    walk_grep(&root_canon, &resolved, &needle, max_results, &mut out);
    ToolExecution::ok(if out.is_empty() {
        "No matches found.".into()
    } else {
        out.join("\n")
    })
}

/// Decode raw command stdout/stderr bytes: prefers valid UTF-8 and falls back
/// to IBM866 (CP866, Russian Windows OEM codepage) so native cmd/dir/findstr
/// messages like "Файл не найден" / "Отказано в доступе" never turn into mojibake.
fn decode_command_output(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    #[cfg(windows)]
    {
        const CP866_HIGH: [char; 128] = [
            'А', 'Б', 'В', 'Г', 'Д', 'Е', 'Ж', 'З', 'И', 'Й', 'К', 'Л', 'М', 'Н', 'О', 'П',
            'Р', 'С', 'Т', 'У', 'Ф', 'Х', 'Ц', 'Ч', 'Ш', 'Щ', 'Ъ', 'Ы', 'Ь', 'Э', 'Ю', 'Я',
            'а', 'б', 'в', 'г', 'д', 'е', 'ж', 'з', 'и', 'й', 'к', 'л', 'м', 'н', 'о', 'п',
            '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐',
            '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧',
            '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀',
            'р', 'с', 'т', 'у', 'ф', 'х', 'ц', 'ч', 'ш', 'щ', 'ъ', 'ы', 'ь', 'э', 'ю', 'я',
            'Ё', 'ё', 'Є', 'є', 'Ї', 'ї', 'Ў', 'ў', '°', '∙', '·', '√', '№', '¤', '■', '\u{00A0}',
        ];
        let mut out = String::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x80 {
                out.push(b as char);
                i += 1;
            } else {
                // Preserve valid UTF-8 sequences when mixed with CP866 bytes in the same stream
                let rem = &bytes[i..];
                let seq_len = if b & 0xE0 == 0xC0 {
                    2
                } else if b & 0xF0 == 0xE0 {
                    3
                } else if b & 0xF8 == 0xF0 {
                    4
                } else {
                    0
                };
                if seq_len > 0 && rem.len() >= seq_len {
                    if let Ok(ch_str) = std::str::from_utf8(&rem[..seq_len]) {
                        out.push_str(ch_str);
                        i += seq_len;
                        continue;
                    }
                }
                out.push(CP866_HIGH[(b - 0x80) as usize]);
                i += 1;
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

async fn tool_run_command(ctx: &ToolContext, args: &Value) -> ToolExecution {
    run_command_with_stderr(ctx,args,&mut None).await
}
pub async fn run_command_with_stderr(ctx: &ToolContext, args: &Value, captured:&mut Option<String>) -> ToolExecution {
    if is_read_only(ctx.mode) {
        return ToolExecution::err(
            "Command execution blocked: current mode is read-only (Plan/Question).",
        );
    }
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'command'");
    };
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 120);

    let mut cmd = {
        #[cfg(windows)]
        {
            let mut c = crate::background_command("cmd.exe");
            let utf8_cmd = format!("chcp 65001>nul & {command}");
            // Use raw_arg with `/d /s /c "..."` so Rust's MSVCRT arg escaping never turns
            // inner double quotes into `\"` (which breaks `powershell -Command "..."` and `$_`).
            c.raw_arg("/d")
                .raw_arg("/s")
                .raw_arg("/c")
                .raw_arg(format!("\"{utf8_cmd}\""));
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = crate::background_command("sh");
            c.args(["-c", command]);
            c
        }
    };
    cmd.current_dir(&ctx.workspace_root)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return ToolExecution::err(format!("Failed to execute command: {e}")),
        Err(_) => return ToolExecution::err(format!("Command timed out after {timeout_secs}s")),
    };

    let code = output.status.code().unwrap_or(-1);
    let mut combined = String::new();
    let stdout = decode_command_output(&output.stdout);
    let stderr = decode_command_output(&output.stderr);
    combined.push_str(&format!("exit_code: {code}\n"));
    if !stdout.is_empty() {
        combined.push_str("stdout:\n");
        combined.push_str(&stdout);
        if !stdout.ends_with('\n') {
            combined.push('\n');
        }
    }
    if !stderr.is_empty() {
        *captured=Some(stderr.replace("\r\n","\n"));
        combined.push_str("stderr:\n");
        combined.push_str(&stderr);
    }
    if combined.len() > MAX_CMD_OUTPUT {
        let mut end=MAX_CMD_OUTPUT;
        while !combined.is_char_boundary(end){end-=1;}
        combined.truncate(end);
        combined.push_str("\n... [truncated]");
    }
    ToolExecution {
        ok: output.status.success(),
        output: combined,
    }
}

async fn tool_browser_navigate(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let Some(url) = args.get("url").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'url'");
    };
    match ctx.browser.navigate(url).await {
        Ok(snap) => ToolExecution::ok(serde_json::to_string_pretty(&snap).unwrap_or_default()),
        Err(e) => ToolExecution::err(e.to_string()),
    }
}

async fn tool_browser_snapshot(ctx: &ToolContext) -> ToolExecution {
    match ctx.browser.snapshot().await {
        Ok(snap) => ToolExecution::ok(serde_json::to_string_pretty(&snap).unwrap_or_default()),
        Err(e) => ToolExecution::err(e.to_string()),
    }
}

async fn tool_browser_screenshot(ctx: &ToolContext) -> ToolExecution {
    match ctx.browser.screenshot_png().await {
        Ok(png) => {
            let dir = ctx.state_dir.join("screenshots");
            if let Err(e) = fs::create_dir_all(&dir) {
                return ToolExecution::err(format!("Cannot create screenshots dir: {e}"));
            }
            let name = format!("shot-{}.png", now());
            let path = dir.join(&name);
            if let Err(e) = fs::write(&path, &png) {
                return ToolExecution::err(format!("Cannot save screenshot: {e}"));
            }
            ToolExecution::ok(format!(
                "Saved screenshot ({} bytes): /api/browser/screenshot/{name}",
                png.len()
            ))
        }
        Err(e) => ToolExecution::err(e.to_string()),
    }
}

async fn tool_browser_click(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let Some(sel) = args.get("selector").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'selector'");
    };
    match ctx.browser.click(sel).await {
        Ok(r) => ToolExecution::ok(r),
        Err(e) => ToolExecution::err(e.to_string()),
    }
}

async fn tool_browser_type(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let Some(sel) = args.get("selector").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'selector'");
    };
    let Some(text) = args.get("text").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'text'");
    };
    match ctx.browser.type_text(sel, text).await {
        Ok(r) => ToolExecution::ok(r),
        Err(e) => ToolExecution::err(e.to_string()),
    }
}

async fn tool_browser_eval(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let Some(expr) = args.get("expression").and_then(Value::as_str) else {
        return ToolExecution::err("Missing 'expression'");
    };
    match ctx.browser.eval(expr).await {
        Ok(v) => ToolExecution::ok(v.to_string()),
        Err(e) => ToolExecution::err(e.to_string()),
    }
}

async fn tool_browser_batch(ctx: &ToolContext, args: &Value) -> ToolExecution {
    let Some(actions) = args.get("actions").and_then(Value::as_array) else {
        return ToolExecution::err("Missing 'actions' array");
    };
    if actions.is_empty() || actions.len() > 16 {
        return ToolExecution::err("'actions' must contain between 1 and 16 items");
    }
    let mut results = Vec::with_capacity(actions.len());
    for (idx, item) in actions.iter().enumerate() {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            return ToolExecution::err(format!("Action #{idx} is missing 'name'"));
        };
        if name == "browser_batch" {
            return ToolExecution::err("Nested 'browser_batch' is not allowed");
        }
        let input = item.get("input").cloned().unwrap_or_else(|| json!({}));
        let exec = match name {
            "browser_navigate" => tool_browser_navigate(ctx, &input).await,
            "browser_snapshot" => tool_browser_snapshot(ctx).await,
            "browser_screenshot" => tool_browser_screenshot(ctx).await,
            "browser_click" => tool_browser_click(ctx, &input).await,
            "browser_type" => tool_browser_type(ctx, &input).await,
            "browser_eval" => tool_browser_eval(ctx, &input).await,
            "browser_wait" => {
                let ms = input
                    .get("ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(250)
                    .clamp(50, 5000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                ToolExecution::ok(format!("Waited {ms}ms"))
            }
            other => ToolExecution::err(format!("Unsupported browser_batch action: {other}")),
        };
        let step_ok = exec.ok;
        results.push(json!({
            "index": idx,
            "name": name,
            "ok": step_ok,
            "output": exec.output,
        }));
        if !step_ok {
            return ToolExecution {
                ok: false,
                output: serde_json::to_string_pretty(&json!({
                    "stopped_at": idx,
                    "results": results,
                }))
                .unwrap_or_default(),
            };
        }
    }
    ToolExecution::ok(
        serde_json::to_string_pretty(&json!({
            "completed": results.len(),
            "results": results,
        }))
        .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(windows)]
    #[tokio::test]
    async fn agent_shell_has_no_visible_console_and_keeps_pipes() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext {
            workspace_root: dir.path().to_path_buf(),
            state_dir: dir.path().join(".state"),
            mode: Mode::Code,
            browser: BrowserController::new(vec![]),
        };
        // Query the console inherited by a nested CLI, not just its redirected streams.
        fs::write(
            dir.path().join("probe.ps1"),
            r#"
Add-Type -Name ConsoleProbe -Namespace Test -MemberDefinition '
[DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();
[DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);'
$hwnd = [Test.ConsoleProbe]::GetConsoleWindow()
if ([Test.ConsoleProbe]::IsWindowVisible($hwnd)) { exit 91 }
[Console]::WriteLine("quiet-stdout")
[Console]::Error.WriteLine("quiet-stderr")
exit 17
"#,
        )
        .unwrap();
        let result = tool_run_command(
            &ctx,
            &json!({"command": "powershell.exe -NoProfile -NonInteractive -File probe.ps1"}),
        )
        .await;
        for marker in ["exit_code: 17", "quiet-stdout", "quiet-stderr"] {
            assert!(result.output.contains(marker), "{}", result.output);
        }
    }

    #[test]
    fn fuzzy_replace_handles_exact_and_indentation() {
        let src = "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n";
        let (out, strat) = fuzzy_replace(src, "let x = 1;", "let x = 2;", false).unwrap();
        assert_eq!(strat, "exact");
        assert!(out.contains("let x = 2;"));

        let (out2, strat2) = fuzzy_replace(
            src,
            "let x = 1;\nprintln!(\"{x}\");",
            "    let x = 3;",
            false,
        )
        .unwrap();
        assert_eq!(strat2, "line_trimmed");
        assert!(out2.contains("let x = 3;"));
    }

    #[tokio::test]
    async fn read_write_edit_grep_and_sandbox() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext {
            workspace_root: dir.path().to_path_buf(),
            state_dir: dir.path().join(".state"),
            mode: Mode::Code,
            browser: BrowserController::new(vec![]),
        };
        let w = execute_tool(
            &ctx,
            "write_file",
            r#"{"path":"hello.txt","content":"line1\nline2\n"}"#,
        )
        .await;
        assert!(w.ok, "{}", w.output);

        let e = execute_tool(
            &ctx,
            "edit_file",
            r#"{"path":"hello.txt","old_text":"line2","new_text":"LINE_TWO"}"#,
        )
        .await;
        assert!(e.ok, "{}", e.output);

        let r = execute_tool(&ctx, "read_file", r#"{"path":"hello.txt"}"#).await;
        assert!(r.ok && r.output.contains("LINE_TWO"), "{}", r.output);

        let g = execute_tool(&ctx, "grep_search", r#"{"query":"line_two"}"#).await;
        assert!(g.ok && g.output.contains("hello.txt:2"), "{}", g.output);

        let escape = execute_tool(&ctx, "read_file", r#"{"path":"../etc/passwd"}"#).await;
        assert!(!escape.ok);

        let ro_ctx = ToolContext {
            mode: Mode::Plan,
            ..ctx
        };
        let blocked =
            execute_tool(&ro_ctx, "write_file", r#"{"path":"a.txt","content":"x"}"#).await;
        assert!(!blocked.ok);
    }
}
