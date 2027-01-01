//! Live Rust RPC handlers for Settings & Workspace capability channels:
//! - `skills` (`CapabilitiesStore::list_skills`, create/save/delete)
//! - `commands` (`CapabilitiesStore::list_commands` + `.zcode/commands/*.md`)
//! - `hooks` (`CapabilitiesStore::list_hooks` / `save_hooks`)
//! - `usage-stats` (`getAppUsageSnapshot` backed by `zcode_core::usage_analytics`)
//! - `file-watcher` (`watch` / `unwatch` / `disposeAll`)
//! - `terminal` (`create` / `write` / `resize` / `dispose` / `listTerminalIdsUnderPath`)

use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{broadcast, mpsc, oneshot},
};
use zcode_core::{
    MessageRole, Store,
    usage_analytics::{HEATMAP_DAYS, UsageRecord, compute_usage_report, format_utc_day_iso},
};
use zcode_tools::capabilities_store::{
    CapabilitiesStore, CapabilityScope, CommandSpec, HookEvent, HookSpec, SkillSpec,
    install_skill_from_github, is_skill_disabled,
};

const SECS_PER_DAY: u64 = 86_400;

#[derive(Clone, Debug)]
pub(crate) enum TerminalEvent {
    Data { id: String, data: String },
    Exit { id: String, code: i32 },
}

struct TerminalSessionHandle {
    cwd: PathBuf,
    stdin_tx: mpsc::UnboundedSender<Vec<u8>>,
    kill_tx: Option<oneshot::Sender<()>>,
    initial_buffer: Arc<Mutex<Option<String>>>,
}

pub(crate) struct TerminalManager {
    next_id: AtomicU64,
    sessions: Arc<Mutex<HashMap<String, TerminalSessionHandle>>>,
    events_tx: broadcast::Sender<TerminalEvent>,
}

impl TerminalManager {
    pub(crate) fn new() -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            next_id: AtomicU64::new(1),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<TerminalEvent> {
        self.events_tx.subscribe()
    }

    pub(crate) fn take_buffered_output(&self, id: &str) -> Option<String> {
        let buf_arc = self
            .sessions
            .lock()
            .ok()
            .and_then(|m| m.get(id).map(|h| Arc::clone(&h.initial_buffer)))?;
        let mut guard = buf_arc.lock().ok()?;
        let out = guard.take().filter(|s| !s.is_empty());
        out
    }

    pub(crate) async fn dispatch(
        &self,
        method: &str,
        arg: &Value,
        workspace: &Path,
    ) -> Result<Value, String> {
        let arg0 = first_arg(arg);
        match method {
            "create" => self.create(arg0, workspace).await,
            "write" => {
                let id = arg0.get("id").and_then(Value::as_str).unwrap_or_default();
                let data = arg0.get("data").and_then(Value::as_str).unwrap_or_default();
                if let Some(handle) = self
                    .sessions
                    .lock()
                    .ok()
                    .and_then(|m| m.get(id).map(|h| h.stdin_tx.clone()))
                {
                    let _ = handle.send(data.as_bytes().to_vec());
                }
                Ok(Value::Null)
            }
            "resize" => Ok(Value::Null),
            "dispose" => {
                let id = arg0.get("id").and_then(Value::as_str).unwrap_or_default();
                if let Some(mut handle) = self.sessions.lock().ok().and_then(|mut m| m.remove(id)) {
                    if let Some(tx) = handle.kill_tx.take() {
                        let _ = tx.send(());
                    }
                }
                Ok(Value::Null)
            }
            "listTerminalIdsUnderPath" => {
                let path_str = arg0.get("path").and_then(Value::as_str).unwrap_or_default();
                let prefix = Path::new(path_str);
                let ids: Vec<String> = self
                    .sessions
                    .lock()
                    .map(|m| {
                        m.iter()
                            .filter(|(_, h)| !path_str.is_empty() && h.cwd.starts_with(prefix))
                            .map(|(id, _)| id.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!(ids))
            }
            _ => Ok(Value::Null),
        }
    }

    async fn create(&self, arg0: &Value, workspace: &Path) -> Result<Value, String> {
        let requested_cwd = arg0
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| workspace.to_path_buf());

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("term-{seq}");

        let (mut cmd, shell_label, use_crlf_norm) = build_shell_command(&requested_cwd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn shell '{shell_label}': {e}"))?;

        let mut child_stdin = child.stdin.take();
        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let initial_buffer: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(Some(String::new())));

        if let Ok(mut map) = self.sessions.lock() {
            map.insert(
                id.clone(),
                TerminalSessionHandle {
                    cwd: requested_cwd,
                    stdin_tx,
                    kill_tx: Some(kill_tx),
                    initial_buffer: Arc::clone(&initial_buffer),
                },
            );
        }

        tokio::spawn(async move {
            let Some(mut stdin) = child_stdin.take() else {
                return;
            };
            while let Some(bytes) = stdin_rx.recv().await {
                if stdin.write_all(&bytes).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });

        if let Some(mut stdout) = child_stdout {
            let tx = self.events_tx.clone();
            let term_id = id.clone();
            let init_buf = Arc::clone(&initial_buffer);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stdout.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut text = decode_terminal_bytes(&buf[..n]);
                    if use_crlf_norm {
                        text = normalize_lf_to_crlf(&text);
                    }
                    if let Ok(mut guard) = init_buf.lock() {
                        if let Some(acc) = guard.as_mut() {
                            if acc.len() < 16_384 {
                                acc.push_str(&text);
                            }
                        }
                    }
                    let _ = tx.send(TerminalEvent::Data {
                        id: term_id.clone(),
                        data: text,
                    });
                }
            });
        }

        if let Some(mut stderr) = child_stderr {
            let tx = self.events_tx.clone();
            let term_id = id.clone();
            let init_buf = Arc::clone(&initial_buffer);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut text = decode_terminal_bytes(&buf[..n]);
                    if use_crlf_norm {
                        text = normalize_lf_to_crlf(&text);
                    }
                    if let Ok(mut guard) = init_buf.lock() {
                        if let Some(acc) = guard.as_mut() {
                            if acc.len() < 16_384 {
                                acc.push_str(&text);
                            }
                        }
                    }
                    let _ = tx.send(TerminalEvent::Data {
                        id: term_id.clone(),
                        data: text,
                    });
                }
            });
        }

        let sessions = Arc::clone(&self.sessions);
        let tx = self.events_tx.clone();
        let term_id = id.clone();
        tokio::spawn(async move {
            let exit_code = tokio::select! {
                _ = kill_rx => {
                    let _ = child.kill().await;
                    0
                }
                status = child.wait() => {
                    status.ok().and_then(|s| s.code()).unwrap_or(0)
                }
            };
            if let Ok(mut map) = sessions.lock() {
                map.remove(&term_id);
            }
            let _ = tx.send(TerminalEvent::Exit {
                id: term_id,
                code: exit_code,
            });
        });

        Ok(json!({
            "id": id,
            "shell": shell_label,
            "fontFamily": "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace",
            "fontSize": 13,
            "fontFamilySource": "fallback",
        }))
    }
}

fn normalize_lf_to_crlf(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_cr = false;
    for ch in input.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

#[cfg(unix)]
fn build_shell_command(cwd: &Path) -> (Command, String, bool) {
    let has_script = Path::new("/usr/bin/script").is_file();
    let shell_bin = if Path::new("/bin/bash").is_file() {
        "/bin/bash"
    } else if Path::new("/usr/bin/bash").is_file() {
        "/usr/bin/bash"
    } else {
        "/bin/sh"
    };
    if has_script {
        let mut cmd = Command::new("/usr/bin/script");
        cmd.args(["-qfc", &format!("{shell_bin} -i"), "/dev/null"])
            .current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");
        return (cmd, shell_bin.to_string(), false);
    }
    let mut cmd = Command::new(shell_bin);
    cmd.current_dir(cwd).env("TERM", "xterm-256color");
    (cmd, shell_bin.to_string(), true)
}

#[cfg(windows)]
fn build_shell_command(cwd: &Path) -> (Command, String, bool) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let shell_bin = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
    let mut cmd = Command::new(&shell_bin);
    cmd.args(["/K", "chcp 65001 >nul"])
        .current_dir(cwd)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .creation_flags(CREATE_NO_WINDOW);
    (cmd, shell_bin, true)
}

fn decode_terminal_bytes(bytes: &[u8]) -> String {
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

pub(crate) struct FileWatcherRegistry {
    next_id: AtomicU64,
}

impl FileWatcherRegistry {
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
        }
    }

    pub(crate) fn dispatch(&self, method: &str) -> Value {
        match method {
            "watch" => {
                let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
                json!({ "id": format!("watch-{seq}") })
            }
            "unwatch" | "disposeAll" => Value::Null,
            _ => Value::Null,
        }
    }
}

fn first_arg(arg: &Value) -> &Value {
    arg.as_array().and_then(|a| a.first()).unwrap_or(arg)
}

fn resolve_workspace_path(arg0: &Value, default_workspace: &Path) -> PathBuf {
    arg0.get("workspacePath")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_workspace.to_path_buf())
}

fn global_zcode_dir() -> PathBuf {
    if let Some(zcode_home) = std::env::var_os("ZCODE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(zcode_home);
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root"))
        .join(".zcode")
}

fn read_disabled_skills(state_dir: &Path) -> HashSet<String> {
    let Ok(raw) = std::fs::read_to_string(state_dir.join("settings.json")) else {
        return HashSet::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return HashSet::new();
    };
    val.get("disabledSkills")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn write_disabled_skills(state_dir: &Path, disabled: &HashSet<String>) -> Result<(), String> {
    let path = state_dir.join("settings.json");
    let mut root: Map<String, Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut sorted: Vec<String> = disabled.iter().cloned().collect();
    sorted.sort();
    root.insert("disabledSkills".into(), json!(sorted));
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let bytes = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|e| format!("Failed to serialize settings.json: {e}"))?;
    std::fs::write(&path, bytes).map_err(|e| format!("Failed to write settings.json: {e}"))
}

fn skill_to_summary(s: SkillSpec, disabled: &HashSet<String>) -> Value {
    let scope_str = match s.scope {
        CapabilityScope::Workspace => "workspace",
        CapabilityScope::Global => "user",
    };
    let enabled = !is_skill_disabled(&s, disabled);
    let source_str = s.source.as_str();
    let source_badge = s.source.badge();
    let path_str = s.path.to_string_lossy().into_owned();
    json!({
        "id": format!("{source_str}:{}", s.slug),
        "name": s.name,
        "description": s.description,
        "body": s.body,
        "path": path_str,
        "sourcePath": path_str,
        "scope": scope_str,
        "source": source_str,
        "sourceBadge": source_badge,
        "readOnly": s.read_only,
        "enabled": enabled,
        "metadata": {
            "slug": s.slug,
            "source": source_str,
            "readOnly": s.read_only,
        },
    })
}

pub(crate) async fn handle_skills(
    method: &str,
    arg: &Value,
    default_workspace: &Path,
    state_dir: &Path,
) -> Result<Value, String> {
    let arg0 = first_arg(arg);
    let ws = resolve_workspace_path(arg0, default_workspace);
    let store = CapabilitiesStore::with_default_global(ws);
    let mut disabled = read_disabled_skills(state_dir);
    match method {
        "list" => {
            let specs = store.list_skills().await.unwrap_or_default();
            let skills: Vec<Value> = specs
                .into_iter()
                .map(|s| skill_to_summary(s, &disabled))
                .collect();
            Ok(json!({
                "skills": skills,
                "capability": {
                    "userScopeAvailable": true,
                },
                "diagnostics": [],
            }))
        }
        "read" | "get" => {
            let target = arg0
                .get("slug")
                .or_else(|| arg0.get("name"))
                .or_else(|| arg0.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let needle = target.rsplit(':').next().unwrap_or(target);
            let specs = store.list_skills().await.unwrap_or_default();
            let found = specs
                .into_iter()
                .find(|s| s.slug.eq_ignore_ascii_case(needle) || s.name.eq_ignore_ascii_case(needle))
                .ok_or_else(|| format!("Skill '{target}' not found"))?;
            Ok(skill_to_summary(found, &disabled))
        }
        "create" | "save" | "update" => {
            // Read-Only Guard (Copy-on-Write): never overwrite external ~/.agents or ~/.claude dirs;
            // fork edits cleanly into ~/.zcode/skills/<slug>/SKILL.md instead.
            let is_external_ro = matches!(
                arg0.get("source").and_then(Value::as_str),
                Some("agents" | "claude")
            ) || arg0.get("readOnly").and_then(Value::as_bool) == Some(true);

            let scope = if is_external_ro {
                CapabilityScope::Global
            } else {
                match arg0.get("scope").and_then(Value::as_str) {
                    Some("user" | "global") => CapabilityScope::Global,
                    _ => CapabilityScope::Workspace,
                }
            };
            let name = arg0
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("new-skill");
            let slug = arg0
                .get("slug")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(name);
            let description = arg0
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let body = arg0.get("body").and_then(Value::as_str).unwrap_or_default();
            let saved = store.save_skill(scope, slug, name, description, body).await?;
            let mut summary = skill_to_summary(saved, &disabled);
            if is_external_ro {
                if let Some(obj) = summary.as_object_mut() {
                    obj.insert("forked".into(), json!(true));
                }
            }
            Ok(summary)
        }
        "setEnabled" | "toggle" => {
            let key = arg0
                .get("id")
                .or_else(|| arg0.get("slug"))
                .or_else(|| arg0.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Missing skill identifier".to_string())?;
            let enabled = arg0
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| disabled.contains(key));
            if enabled {
                let short = key.rsplit(':').next().unwrap_or(key);
                disabled.retain(|d| {
                    !d.eq_ignore_ascii_case(key)
                        && !d.eq_ignore_ascii_case(short)
                        && !d.rsplit(':').next().is_some_and(|s| s.eq_ignore_ascii_case(short))
                });
            } else {
                disabled.insert(key.to_string());
            }
            write_disabled_skills(state_dir, &disabled)?;
            Ok(json!({ "ok": true, "id": key, "enabled": enabled }))
        }
        "install" | "installFromGithub" => {
            let reference = arg0
                .get("url")
                .or_else(|| arg0.get("repo"))
                .or_else(|| arg0.get("source"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing GitHub 'url' or 'repo'".to_string())?;
            let slug_override = arg0.get("slug").and_then(Value::as_str);
            let saved = install_skill_from_github(&store, reference, slug_override).await?;
            Ok(skill_to_summary(saved, &disabled))
        }
        "delete" | "remove" => {
            if matches!(
                arg0.get("source").and_then(Value::as_str),
                Some("agents" | "claude")
            ) || arg0.get("readOnly").and_then(Value::as_bool) == Some(true)
            {
                return Err(
                    "External read-only skills (~/.agents, ~/.claude) cannot be deleted from ZCode; disable them instead."
                        .to_string(),
                );
            }
            let scope = match arg0.get("scope").and_then(Value::as_str) {
                Some("user" | "global") => CapabilityScope::Global,
                _ => CapabilityScope::Workspace,
            };
            let slug = arg0
                .get("slug")
                .or_else(|| arg0.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let deleted = store.delete_skill(scope, slug).await?;
            Ok(json!({ "ok": deleted }))
        }
        _ => Ok(Value::Null),
    }
}

fn command_to_user_command(cmd: CommandSpec, ws: &Path) -> Value {
    let is_global = matches!(cmd.scope, CapabilityScope::Global);
    let dir_path = if is_global {
        global_zcode_dir().join("commands")
    } else {
        ws.join(".zcode").join("commands")
    };
    let file_path = dir_path.join(format!("{}.md", cmd.name));
    let mut loc = Map::new();
    loc.insert("source".into(), json!("zcode"));
    loc.insert(
        "scope".into(),
        json!(if is_global { "user" } else { "project" }),
    );
    loc.insert("directoryPath".into(), json!(dir_path.to_string_lossy()));
    if !is_global {
        loc.insert("projectPath".into(), json!(ws.to_string_lossy()));
    }

    let mut obj = Map::new();
    obj.insert("id".into(), json!(cmd.id));
    obj.insert("name".into(), json!(cmd.name));
    obj.insert("prompt".into(), json!(cmd.prompt));
    obj.insert("content".into(), json!(cmd.prompt));
    obj.insert("filePath".into(), json!(file_path.to_string_lossy()));
    if !cmd.description.is_empty() {
        obj.insert("description".into(), json!(cmd.description));
    }
    if let Some(hint) = cmd.arg_hint.filter(|h| !h.is_empty()) {
        obj.insert("argumentHint".into(), json!(hint));
    }
    obj.insert("source".into(), json!("user"));
    obj.insert("agentSource".into(), json!("zcodeAgent"));
    obj.insert("location".into(), Value::Object(loc));
    obj.insert("enabled".into(), json!(true));
    obj.insert(
        "scope".into(),
        json!(if is_global { "global" } else { "project" }),
    );
    if !is_global {
        obj.insert("projectPath".into(), json!(ws.to_string_lossy()));
    }
    Value::Object(obj)
}

fn scan_markdown_commands(ws: &Path) -> Vec<CommandSpec> {
    let mut out = Vec::new();
    let roots = [
        (ws.join(".zcode").join("commands"), CapabilityScope::Workspace),
        (global_zcode_dir().join("commands"), CapabilityScope::Global),
    ];
    for (dir, scope) in roots {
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
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            let description = body
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with("---"))
                .map(|l| l.trim_start_matches('#').trim().to_string())
                .unwrap_or_default();
            out.push(CommandSpec {
                id: format!(
                    "{}:{}",
                    if matches!(scope, CapabilityScope::Global) {
                        "user"
                    } else {
                        "project"
                    },
                    stem
                ),
                name: stem.to_string(),
                description,
                arg_hint: None,
                prompt: body,
                scope,
            });
        }
    }
    out
}

pub(crate) async fn handle_commands(
    method: &str,
    arg: &Value,
    default_workspace: &Path,
) -> Result<Value, String> {
    let arg0 = first_arg(arg);
    let ws = resolve_workspace_path(arg0, default_workspace);
    let store = CapabilitiesStore::with_default_global(ws.clone());
    match method {
        "list" => {
            let mut seen = HashSet::new();
            let mut specs = Vec::new();
            for cmd in store.list_commands().await.unwrap_or_default() {
                if seen.insert((cmd.scope as u8, cmd.name.clone())) {
                    specs.push(cmd);
                }
            }
            for cmd in scan_markdown_commands(&ws) {
                if seen.insert((cmd.scope as u8, cmd.name.clone())) {
                    specs.push(cmd);
                }
            }
            specs.sort_by(|a, b| a.name.cmp(&b.name));
            let user_commands: Vec<Value> = specs
                .into_iter()
                .map(|c| command_to_user_command(c, &ws))
                .collect();
            Ok(json!({
                "commands": user_commands,
                "userCommands": user_commands,
                "pluginCommands": [],
                "capability": {
                    "userScopeAvailable": true,
                },
            }))
        }
        "create" | "save" | "update" => {
            let cfg = arg0.get("config").unwrap_or(arg0);
            let scope = match arg0
                .get("storageLevel")
                .or_else(|| cfg.get("scope"))
                .and_then(Value::as_str)
            {
                Some("user" | "global") => CapabilityScope::Global,
                _ => CapabilityScope::Workspace,
            };
            let name = cfg
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("command")
                .trim()
                .trim_start_matches('/')
                .to_string();
            let prompt = cfg
                .get("prompt")
                .or_else(|| cfg.get("content"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let description = cfg
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arg_hint = cfg
                .get("argumentHint")
                .and_then(Value::as_str)
                .map(str::to_string);

            let mut existing: Vec<CommandSpec> = store
                .list_commands()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|c| c.scope == scope && c.name != name)
                .collect();
            let spec = CommandSpec {
                id: format!(
                    "{}:{name}",
                    if matches!(scope, CapabilityScope::Global) {
                        "user"
                    } else {
                        "project"
                    }
                ),
                name,
                description,
                arg_hint,
                prompt,
                scope,
            };
            existing.push(spec.clone());
            store.save_commands(scope, &existing).await?;
            Ok(command_to_user_command(spec, &ws))
        }
        "delete" | "remove" => {
            let target_id = arg0
                .get("commandId")
                .or_else(|| arg0.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            for scope in [CapabilityScope::Workspace, CapabilityScope::Global] {
                let all: Vec<CommandSpec> = store
                    .list_commands()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| c.scope == scope)
                    .collect();
                let filtered: Vec<CommandSpec> = all
                    .iter()
                    .filter(|c| c.id != target_id && c.name != target_id)
                    .cloned()
                    .collect();
                if filtered.len() != all.len() {
                    let _ = store.save_commands(scope, &filtered).await;
                }
            }
            Ok(Value::Null)
        }
        _ => Ok(Value::Null),
    }
}

fn hook_to_json(h: HookSpec, ws: &Path) -> Value {
    let is_global = matches!(h.scope, CapabilityScope::Global);
    let dir_path = if is_global {
        global_zcode_dir()
    } else {
        ws.join(".zcode")
    };
    let mut loc = Map::new();
    loc.insert("source".into(), json!("zcode"));
    loc.insert(
        "scope".into(),
        json!(if is_global { "user" } else { "project" }),
    );
    loc.insert("directoryPath".into(), json!(dir_path.to_string_lossy()));
    if !is_global {
        loc.insert("projectPath".into(), json!(ws.to_string_lossy()));
    }

    let mut obj = Map::new();
    obj.insert("id".into(), json!(h.id));
    obj.insert("event".into(), json!(h.event.as_str()));
    if !h.matcher.is_empty() {
        obj.insert("matcher".into(), json!(h.matcher));
    }
    obj.insert("type".into(), json!("command"));
    obj.insert("command".into(), json!(h.command));
    obj.insert("enabled".into(), json!(h.enabled));
    obj.insert("editable".into(), json!(true));
    obj.insert("location".into(), Value::Object(loc));
    Value::Object(obj)
}

fn parse_hook_event(raw: &str) -> HookEvent {
    match raw {
        "PostToolUse" => HookEvent::PostToolUse,
        "Stop" => HookEvent::Stop,
        _ => HookEvent::PreToolUse,
    }
}

pub(crate) async fn handle_hooks(
    method: &str,
    arg: &Value,
    default_workspace: &Path,
) -> Result<Value, String> {
    let arg0 = first_arg(arg);
    let ws = resolve_workspace_path(arg0, default_workspace);
    let scope_filter = arg0.get("scope").and_then(Value::as_str).unwrap_or("all");
    let store = CapabilitiesStore::with_default_global(ws.clone());
    match method {
        "loadHooks" => {
            let specs = store.list_hooks().await.unwrap_or_default();
            let hooks: Vec<Value> = specs
                .into_iter()
                .filter(|h| scope_filter != "user" || matches!(h.scope, CapabilityScope::Global))
                .map(|h| hook_to_json(h, &ws))
                .collect();
            Ok(json!({
                "hooks": hooks,
                "hooksEnabled": true,
                "trustStoreCorrupt": false,
            }))
        }
        "saveHooks" => {
            let target_scope = if scope_filter == "user" {
                CapabilityScope::Global
            } else {
                CapabilityScope::Workspace
            };
            let specs: Vec<HookSpec> = arg0
                .get("hooks")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .map(|(idx, item)| HookSpec {
                            id: item
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("hook-{}", idx + 1)),
                            event: parse_hook_event(
                                item.get("event")
                                    .and_then(Value::as_str)
                                    .unwrap_or("PreToolUse"),
                            ),
                            matcher: item
                                .get("matcher")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            command: item
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            enabled: item.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                            scope: target_scope,
                        })
                        .collect()
                })
                .unwrap_or_default();
            store.save_hooks(target_scope, &specs).await?;
            Ok(Value::Null)
        }
        _ => Ok(Value::Null),
    }
}

pub(crate) fn handle_usage_stats(method: &str, arg: &Value, store: &Arc<Mutex<Store>>) -> Value {
    let arg0 = first_arg(arg);
    match method {
        "getAppUsageSnapshot" => build_app_usage_snapshot(arg0, store),
        _ => Value::Null,
    }
}

fn build_app_usage_snapshot(arg0: &Value, store: &Arc<Mutex<Store>>) -> Value {
    let range = match arg0.get("range").and_then(Value::as_str) {
        Some("all") => "all",
        Some("30d") => "30d",
        _ => "7d",
    };
    let time_zone = arg0
        .get("timeZone")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("UTC");

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let period_days: u32 = match range {
        "7d" => 7,
        "30d" => 30,
        _ => 30,
    };
    let min_ts = match range {
        "7d" => now_secs.saturating_sub(7 * SECS_PER_DAY),
        "30d" => now_secs.saturating_sub(30 * SECS_PER_DAY),
        _ => 0,
    };

    let snapshot = store
        .lock()
        .map(|s| s.snapshot())
        .unwrap_or_else(|_| Arc::new(zcode_core::Workspace::default()));

    let mut records: Vec<UsageRecord> = Vec::new();
    let mut total_input: u64 = 0;
    let mut total_output: u64 = 0;
    let mut total_turns: u64 = 0;
    let mut active_sessions: HashSet<u64> = HashSet::new();
    let mut tool_calls: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut model_stats: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    let mut turns_by_day: BTreeMap<u64, u64> = BTreeMap::new();
    let mut tools_by_day: BTreeMap<u64, u64> = BTreeMap::new();

    for task in &snapshot.tasks {
        let mut prev_ts: Option<u64> = None;
        for msg in &task.messages {
            let ts = msg.created;
            let in_range = ts >= min_ts && ts <= now_secs.saturating_add(60);
            if !in_range {
                prev_ts = Some(ts);
                continue;
            }
            let day = ts / SECS_PER_DAY;
            active_sessions.insert(task.id);

            if matches!(msg.role, MessageRole::Assistant) {
                total_turns += 1;
                *turns_by_day.entry(day).or_insert(0) += 1;
                let (in_tok, out_tok) = msg
                    .usage
                    .map(|u| (u.input_tokens, u.output_tokens))
                    .unwrap_or((0, 0));
                total_input = total_input.saturating_add(in_tok);
                total_output = total_output.saturating_add(out_tok);
                let dur = prev_ts.map(|p| ts.saturating_sub(p).min(3600)).unwrap_or(0);
                let model_name = if msg.model.trim().is_empty() {
                    "unknown".to_string()
                } else {
                    msg.model.trim().to_string()
                };
                let entry = model_stats.entry(model_name.clone()).or_insert((0, 0, 0));
                entry.0 = entry.0.saturating_add(in_tok);
                entry.1 = entry.1.saturating_add(out_tok);
                entry.2 += 1;
                records.push(UsageRecord {
                    timestamp_secs: ts,
                    task_id: task.id,
                    model: model_name,
                    input_tokens: in_tok,
                    output_tokens: out_tok,
                    duration_secs: dur,
                });
            }

            if let Some(tool) = msg.tool_name.as_deref().filter(|t| !t.is_empty()) {
                *tools_by_day.entry(day).or_insert(0) += 1;
                let entry = tool_calls.entry(tool.to_string()).or_insert((0, 0));
                entry.0 += 1;
                if msg.text.to_lowercase().contains("error") {
                    entry.1 += 1;
                }
            }
            prev_ts = Some(ts);
        }
    }

    let report = compute_usage_report(&records, now_secs, period_days);
    let total_tokens = report.total_tokens;
    let total_tool_calls: u64 = tool_calls.values().map(|(c, _)| *c).sum();
    let total_tool_errors: u64 = tool_calls.values().map(|(_, e)| *e).sum();
    let tool_error_rate = if total_tool_calls == 0 {
        0.0
    } else {
        total_tool_errors as f64 / total_tool_calls as f64
    };

    let today_day = now_secs / SECS_PER_DAY;
    let start_day = today_day.saturating_sub((HEATMAP_DAYS as u64).saturating_sub(1));
    let max_heatmap_tokens = report.heatmap_364.iter().copied().max().unwrap_or(0);
    let mut weeks = Vec::with_capacity(HEATMAP_DAYS / 7);
    let mut active_days_count: u64 = 0;

    for w in 0..(HEATMAP_DAYS / 7) {
        let mut days = Vec::with_capacity(7);
        for d in 0..7 {
            let idx = w * 7 + d;
            let day_num = start_day + idx as u64;
            let tokens = report.heatmap_364.get(idx).copied().unwrap_or(0);
            let turn_count = turns_by_day.get(&day_num).copied().unwrap_or(0);
            let tool_count = tools_by_day.get(&day_num).copied().unwrap_or(0);
            if tokens > 0 || turn_count > 0 {
                active_days_count += 1;
            }
            let level: u8 = if tokens == 0 {
                0
            } else if max_heatmap_tokens == 0 {
                1
            } else {
                let ratio = tokens as f64 / max_heatmap_tokens as f64;
                if ratio <= 0.25 {
                    1
                } else if ratio <= 0.50 {
                    2
                } else if ratio <= 0.75 {
                    3
                } else {
                    4
                }
            };
            days.push(json!({
                "date": format_utc_day_iso(day_num),
                "level": level,
                "totalTokens": tokens,
                "turnCount": turn_count,
                "toolCallCount": tool_count,
            }));
        }
        weeks.push(json!({
            "weekIndex": w,
            "days": days,
        }));
    }

    let mut daily_map: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for series in &report.daily_by_model {
        for pt in &series.points {
            let entry = daily_map.entry(pt.date.clone()).or_default();
            if pt.tokens > 0 {
                entry.push(json!({
                    "modelId": series.model,
                    "totalTokens": pt.tokens,
                }));
            }
        }
    }
    let daily_model_usage: Vec<Value> = daily_map
        .into_iter()
        .map(|(date, models)| json!({ "date": date, "models": models }))
        .collect();

    let mut models_vec: Vec<(String, u64, u64, u64)> = model_stats
        .into_iter()
        .map(|(m, (inp, out, reqs))| (m, inp, out, reqs))
        .collect();
    models_vec.sort_by(|a, b| (b.1 + b.2).cmp(&(a.1 + a.2)).then_with(|| a.0.cmp(&b.0)));

    let models_json: Vec<Value> = models_vec
        .iter()
        .map(|(model_id, inp, out, reqs)| {
            let tot = inp.saturating_add(*out);
            let share = if total_tokens == 0 {
                0.0
            } else {
                tot as f64 / total_tokens as f64
            };
            json!({
                "modelId": model_id,
                "totalTokens": tot,
                "inputTokens": inp,
                "outputTokens": out,
                "requestCount": reqs,
                "share": share,
            })
        })
        .collect();

    let favorite_model = models_vec.first().map(|(model_id, inp, out, _)| {
        let tot = inp.saturating_add(*out);
        let share = if total_tokens == 0 {
            0.0
        } else {
            tot as f64 / total_tokens as f64
        };
        json!({
            "modelId": model_id,
            "totalTokens": tot,
            "share": share,
        })
    });

    let tools_json: Vec<Value> = tool_calls
        .into_iter()
        .map(|(tool_name, (call_count, error_count))| {
            let error_rate = if call_count == 0 {
                0.0
            } else {
                error_count as f64 / call_count as f64
            };
            json!({
                "toolName": tool_name,
                "callCount": call_count,
                "errorCount": error_count,
                "errorRate": error_rate,
                "avgDurationMs": Value::Null,
            })
        })
        .collect();

    json!({
        "range": range,
        "generatedAt": now_secs.saturating_mul(1000),
        "timeZone": time_zone,
        "source": "agent-db",
        "summary": {
            "totalTokens": total_tokens,
            "inputTokens": total_input,
            "outputTokens": total_output,
            "reasoningTokens": 0,
            "cacheCreationTokens": 0,
            "cacheReadTokens": 0,
            "cacheHitRate": 0.0,
            "totalSessions": active_sessions.len(),
            "totalTurns": total_turns,
            "toolCallCount": total_tool_calls,
            "toolErrorRate": tool_error_rate,
            "modelErrorRate": 0.0,
            "avgTimeToFirstTokenMs": Value::Null,
            "avgTurnDurationMs": Value::Null,
            "activeDays": active_days_count,
            "currentStreakDays": report.current_streak_days,
            "longestSessionMs": report.longest_session_secs.saturating_mul(1000),
            "longestStreakDays": report.longest_streak_days,
            "peakDayTokens": report.peak_day_tokens,
            "favoriteModel": favorite_model,
        },
        "heatmap": {
            "startDate": format_utc_day_iso(start_day),
            "endDate": format_utc_day_iso(today_day),
            "maxTokens": max_heatmap_tokens,
            "weeks": weeks,
        },
        "dailyModelUsage": daily_model_usage,
        "models": models_json,
        "tools": tools_json,
    })
}

// ---------------------------------------------------------------------------
// memory.* (IMemoryService)
// ---------------------------------------------------------------------------

fn resolve_user_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn is_valid_memory_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains('/')
        && !seg.contains('\\')
        && !seg.contains('\0')
}

fn is_memory_markdown_file(name: &str) -> bool {
    is_valid_memory_segment(name) && name.to_ascii_lowercase().ends_with(".md")
}

fn system_time_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn resolve_memory_workspace_label(workspace_id: &str) -> String {
    let trimmed = workspace_id.trim_matches('-');
    if trimmed.is_empty() {
        return workspace_id.to_owned();
    }
    trimmed
        .rsplit('-')
        .find(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_owned()
}

fn agent_memory_filename(agent_id: &str) -> &'static str {
    match agent_id.trim().to_ascii_lowercase().as_str() {
        "gemini" => "GEMINI.md",
        "codex" => "AGENTS.md",
        _ => "CLAUDE.md",
    }
}

fn list_project_memories_in(projects_root: &Path) -> Vec<Value> {
    let Ok(project_entries) = std::fs::read_dir(projects_root) else {
        return Vec::new();
    };
    let mut workspaces: Vec<(u64, String, Value)> = Vec::new();

    for entry in project_entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let workspace_id = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_memory_segment(&workspace_id) {
            continue;
        }
        let memory_root = entry.path().join("memory");
        let Ok(mem_meta) = std::fs::symlink_metadata(&memory_root) else {
            continue;
        };
        if !mem_meta.is_dir() || mem_meta.file_type().is_symlink() {
            continue;
        }
        let Ok(mem_entries) = std::fs::read_dir(&memory_root) else {
            continue;
        };

        let mut files: Vec<(bool, u64, String, Value)> = Vec::new();
        for mem_entry in mem_entries.flatten() {
            let Ok(mft) = mem_entry.file_type() else {
                continue;
            };
            if !mft.is_file() || mft.is_symlink() {
                continue;
            }
            let name = mem_entry.file_name().to_string_lossy().into_owned();
            if !is_memory_markdown_file(&name) {
                continue;
            }
            let path = mem_entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.file_type().is_symlink() {
                continue;
            }
            let updated_at = meta.modified().map(system_time_ms).unwrap_or(0);
            let is_index = name == "MEMORY.md";
            files.push((
                is_index,
                updated_at,
                name.clone(),
                json!({
                    "name": name,
                    "path": path.to_string_lossy(),
                    "kind": if is_index { "index" } else { "item" },
                    "size": meta.len(),
                    "updatedAt": updated_at,
                }),
            ));
        }

        if files.is_empty() {
            continue;
        }
        files.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let latest = files.iter().map(|f| f.1).max().unwrap_or(0);
        let file_values: Vec<Value> = files.into_iter().map(|f| f.3).collect();
        workspaces.push((
            latest,
            workspace_id.clone(),
            json!({
                "id": workspace_id,
                "label": resolve_memory_workspace_label(&workspace_id),
                "updatedAt": latest,
                "files": file_values,
            }),
        ));
    }

    workspaces.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    workspaces.into_iter().map(|w| w.2).collect()
}

pub async fn handle_memory(
    method: &str,
    arg: &Value,
    default_workspace: &Path,
) -> Result<Value, String> {
    let first = arg.as_array().and_then(|a| a.first());
    let home = resolve_user_home_dir();
    let claude_dir = home.join(".claude");
    let projects_root = claude_dir.join("projects");

    match method {
        "getUserMemoryDirectory" => {
            let dir = claude_dir.join("memory");
            let _ = std::fs::create_dir_all(&dir);
            Ok(json!({ "path": dir.to_string_lossy() }))
        }
        "listProjectMemories" => Ok(Value::Array(list_project_memories_in(&projects_root))),
        "readProjectMemoryFile" => {
            let workspace_id = first
                .and_then(|v| v.get("workspaceId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let file_name = first
                .and_then(|v| v.get("fileName"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !is_valid_memory_segment(workspace_id) || !is_memory_markdown_file(file_name) {
                return Err("Invalid Project Memory path".into());
            }
            let file_path = projects_root
                .join(workspace_id)
                .join("memory")
                .join(file_name);
            let meta = std::fs::symlink_metadata(&file_path)
                .map_err(|e| format!("Failed to stat memory file: {e}"))?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err("Invalid Project Memory file".into());
            }
            let content = std::fs::read_to_string(&file_path)
                .map_err(|e| format!("Failed to read memory file: {e}"))?;
            let updated_at = meta.modified().map(system_time_ms).unwrap_or(0);
            Ok(json!({
                "content": content,
                "updatedAt": updated_at,
            }))
        }
        "loadMemory" => {
            let ws = first
                .and_then(|v| v.get("workspacePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| default_workspace.to_path_buf());
            let agent_id = first
                .and_then(|v| v.get("agentId"))
                .and_then(Value::as_str)
                .unwrap_or("claude");
            let file_path = ws.join(agent_memory_filename(agent_id));
            match std::fs::read_to_string(&file_path) {
                Ok(content) => {
                    let updated_at = std::fs::metadata(&file_path)
                        .and_then(|m| m.modified())
                        .map(system_time_ms)
                        .unwrap_or(0);
                    Ok(json!({
                        "memory": {
                            "agentId": agent_id,
                            "workspacePath": ws.to_string_lossy(),
                            "filePath": file_path.to_string_lossy(),
                            "content": content,
                            "updatedAt": updated_at,
                        }
                    }))
                }
                Err(_) => Ok(json!({ "memory": Value::Null })),
            }
        }
        "saveMemory" => {
            let ws = first
                .and_then(|v| v.get("workspacePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| default_workspace.to_path_buf());
            let agent_id = first
                .and_then(|v| v.get("agentId"))
                .and_then(Value::as_str)
                .unwrap_or("claude");
            let content = first
                .and_then(|v| v.get("config"))
                .and_then(|c| c.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let file_path = ws.join(agent_memory_filename(agent_id));
            std::fs::write(&file_path, content)
                .map_err(|e| format!("Failed to write memory file: {e}"))?;
            Ok(Value::Null)
        }
        "clearMemory" => {
            let ws = first
                .and_then(|v| v.get("workspacePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| default_workspace.to_path_buf());
            let agent_id = first
                .and_then(|v| v.get("agentId"))
                .and_then(Value::as_str)
                .unwrap_or("claude");
            let file_path = ws.join(agent_memory_filename(agent_id));
            if file_path.exists() {
                let _ = std::fs::remove_file(&file_path);
            }
            Ok(Value::Null)
        }
        other => Err(format!("Unsupported memory method: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn skills_commands_hooks_return_expected_shapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills = handle_skills("list", &json!([{}]), dir.path(), dir.path())
            .await
            .expect("skills.list");
        assert!(skills["skills"].is_array());
        assert_eq!(skills["capability"]["userScopeAvailable"], true);

        let commands = handle_commands("list", &json!([{}]), dir.path())
            .await
            .expect("commands.list");
        assert!(commands["commands"].is_array());
        assert!(commands["userCommands"].is_array());
        assert_eq!(commands["capability"]["userScopeAvailable"], true);

        let hooks = handle_hooks("loadHooks", &json!([{ "scope": "all" }]), dir.path())
            .await
            .expect("hooks.loadHooks");
        assert!(hooks["hooks"].is_array());
        assert_eq!(hooks["hooksEnabled"], true);
        assert_eq!(hooks["trustStoreCorrupt"], false);
    }

    #[test]
    fn usage_snapshot_matches_strict_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Mutex::new(Store::open(dir.path()).expect("store")));
        let snap = handle_usage_stats(
            "getAppUsageSnapshot",
            &json!([{ "range": "7d", "timeZone": "UTC" }]),
            &store,
        );
        assert_eq!(snap["range"], "7d");
        assert_eq!(snap["source"], "agent-db");
        assert_eq!(snap["timeZone"], "UTC");
        assert_eq!(snap["heatmap"]["weeks"].as_array().map(|w| w.len()), Some(52));
        assert!(snap["summary"]["totalTokens"].is_number());
        assert!(snap["models"].is_array());
        assert!(snap["tools"].is_array());
    }

    #[test]
    fn file_watcher_issues_monotonic_ids() {
        let reg = FileWatcherRegistry::new();
        let a = reg.dispatch("watch");
        let b = reg.dispatch("watch");
        assert_eq!(a["id"], "watch-1");
        assert_eq!(b["id"], "watch-2");
        assert_eq!(reg.dispatch("unwatch"), Value::Null);
    }

    #[tokio::test]
    async fn memory_rpc_lists_reads_and_persists_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj_mem = dir.path().join("demo-proj").join("memory");
        std::fs::create_dir_all(&proj_mem).expect("mkdir");
        std::fs::write(proj_mem.join("MEMORY.md"), "# Index\n").expect("write index");
        std::fs::write(proj_mem.join("notes.md"), "hello").expect("write notes");

        let listed = list_project_memories_in(dir.path());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], "demo-proj");
        let files = listed[0]["files"].as_array().expect("files array");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["name"], "MEMORY.md");
        assert_eq!(files[0]["kind"], "index");

        handle_memory(
            "saveMemory",
            &json!([{
                "workspacePath": dir.path().to_string_lossy(),
                "agentId": "claude",
                "config": { "content": "remember this" }
            }]),
            dir.path(),
        )
        .await
        .expect("saveMemory");
        let loaded = handle_memory(
            "loadMemory",
            &json!([{
                "workspacePath": dir.path().to_string_lossy(),
                "agentId": "claude"
            }]),
            dir.path(),
        )
        .await
        .expect("loadMemory");
        assert_eq!(loaded["memory"]["content"], "remember this");
    }
}
