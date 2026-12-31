use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

pub const MAX_SYSTEM_CONTEXT_BYTES: usize = 24 * 1024;
const MAX_HOOK_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CapabilityScope {
    #[default]
    Workspace,
    Global,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SkillSource {
    #[default]
    Workspace,
    Zcode,
    Agents,
    Claude,
}

impl SkillSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Zcode => "zcode",
            Self::Agents => "agents",
            Self::Claude => "claude",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Workspace => "Workspace",
            Self::Zcode => "ZCode",
            Self::Agents => "Agents",
            Self::Claude => "Claude",
        }
    }

    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Agents | Self::Claude)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSpec {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub scope: CapabilityScope,
    #[serde(default)]
    pub source: SkillSource,
    #[serde(default)]
    pub read_only: bool,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub arg_hint: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub scope: CapabilityScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    Stop,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::Stop => "Stop",
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSpec {
    pub id: String,
    pub event: HookEvent,
    #[serde(default)]
    pub matcher: String,
    pub command: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub scope: CapabilityScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRunResult {
    pub hook_id: String,
    pub event: HookEvent,
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub blocked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub file_name: String,
    pub content: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CapabilitiesStore {
    workspace_zcode_dir: PathBuf,
    global_zcode_dir: Option<PathBuf>,
    /// External read-only skill directories scanned in ascending priority order
    /// (later entries override earlier ones; ZCode global & workspace always win).
    extra_readonly_skill_roots: Vec<(SkillSource, PathBuf)>,
}

impl CapabilitiesStore {
    pub fn new(workspace_root: PathBuf, global_zcode_dir: Option<PathBuf>) -> Self {
        let workspace_zcode_dir = if workspace_root.ends_with(".zcode") {
            workspace_root
        } else {
            workspace_root.join(".zcode")
        };
        Self {
            workspace_zcode_dir,
            global_zcode_dir,
            extra_readonly_skill_roots: Vec::new(),
        }
    }

    pub fn with_readonly_skill_roots(mut self, roots: Vec<(SkillSource, PathBuf)>) -> Self {
        self.extra_readonly_skill_roots = roots;
        self
    }

    pub fn with_default_global(workspace_root: PathBuf) -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let global = std::env::var_os("ZCODE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".zcode")));
        let mut store = Self::new(workspace_root, global);
        if let Some(h) = home {
            // Ascending priority: Claude (4th) -> Agents (3rd) -> ZCode global (2nd) -> Workspace (1st)
            store.extra_readonly_skill_roots = vec![
                (SkillSource::Claude, h.join(".claude").join("skills")),
                (SkillSource::Agents, h.join(".agents").join("skills")),
            ];
        }
        store
    }

    fn base_dir(&self, scope: CapabilityScope) -> Result<&Path, String> {
        match scope {
            CapabilityScope::Workspace => Ok(&self.workspace_zcode_dir),
            CapabilityScope::Global => self
                .global_zcode_dir
                .as_deref()
                .ok_or_else(|| "Global ~/.zcode directory is not configured".to_string()),
        }
    }

    /// Lists skills merged across 4 priority tiers (highest wins on slug collision):
    /// 1. `<workspace>/.zcode/skills/` (RW)
    /// 2. `~/.zcode/skills/` (RW)
    /// 3. `~/.agents/skills/` (RO)
    /// 4. `~/.claude/skills/` (RO)
    pub async fn list_skills(&self) -> Result<Vec<SkillSpec>, String> {
        let mut by_key: BTreeMap<String, SkillSpec> = BTreeMap::new();

        for (source, root_dir) in &self.extra_readonly_skill_roots {
            for skill in load_skills_from_root(root_dir, CapabilityScope::Global, *source)
                .await
                .unwrap_or_default()
            {
                by_key.insert(skill.slug.to_ascii_lowercase(), skill);
            }
        }

        if let Some(global_dir) = &self.global_zcode_dir {
            for skill in load_skills_from_root(
                &global_dir.join("skills"),
                CapabilityScope::Global,
                SkillSource::Zcode,
            )
            .await?
            {
                by_key.insert(skill.slug.to_ascii_lowercase(), skill);
            }
        }

        for skill in load_skills_from_root(
            &self.workspace_zcode_dir.join("skills"),
            CapabilityScope::Workspace,
            SkillSource::Workspace,
        )
        .await?
        {
            by_key.insert(skill.slug.to_ascii_lowercase(), skill);
        }

        Ok(by_key.into_values().collect())
    }

    pub async fn save_skill(
        &self,
        scope: CapabilityScope,
        slug: &str,
        name: &str,
        description: &str,
        body: &str,
    ) -> Result<SkillSpec, String> {
        let clean_slug = sanitize_slug(slug)?;
        let base = self.base_dir(scope)?;
        let skill_dir = base.join("skills").join(&clean_slug);
        tokio::fs::create_dir_all(&skill_dir)
            .await
            .map_err(|e| format!("Failed to create skill dir '{}': {e}", skill_dir.display()))?;

        let skill_path = skill_dir.join("SKILL.md");
        let effective_name_owned = if name.trim().is_empty() {
            clean_slug.clone()
        } else {
            name.trim().to_string()
        };

        let formatted = format!(
            "---\nname: {}\ndescription: {}\n---\n\n{}\n",
            yaml_quote_if_needed(&effective_name_owned),
            yaml_quote_if_needed(description.trim()),
            body.trim()
        );

        atomic_write_bytes(&skill_path, formatted.as_bytes()).await?;

        let source = match scope {
            CapabilityScope::Workspace => SkillSource::Workspace,
            CapabilityScope::Global => SkillSource::Zcode,
        };
        Ok(SkillSpec {
            slug: clean_slug,
            name: effective_name_owned,
            description: description.trim().to_string(),
            body: body.trim().to_string(),
            scope,
            source,
            read_only: false,
            path: skill_path,
        })
    }

    pub async fn delete_skill(&self, scope: CapabilityScope, slug: &str) -> Result<bool, String> {
        let clean_slug = sanitize_slug(slug)?;
        let dir = self.base_dir(scope)?.join("skills").join(clean_slug);
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("Failed to delete skill '{}': {e}", dir.display())),
        }
    }

    pub async fn list_commands(&self) -> Result<Vec<CommandSpec>, String> {
        let mut by_name: BTreeMap<String, CommandSpec> = BTreeMap::new();

        if let Some(global_dir) = &self.global_zcode_dir {
            let global_cmds: Vec<CommandSpec> =
                read_json_list_or_wrapped(&global_dir.join("commands.json"), "commands").await?;
            for mut cmd in global_cmds {
                cmd.scope = CapabilityScope::Global;
                by_name.insert(cmd.name.clone(), cmd);
            }
        }

        let ws_cmds: Vec<CommandSpec> = read_json_list_or_wrapped(
            &self.workspace_zcode_dir.join("commands.json"),
            "commands",
        )
        .await?;
        for mut cmd in ws_cmds {
            cmd.scope = CapabilityScope::Workspace;
            by_name.insert(cmd.name.clone(), cmd);
        }

        Ok(by_name.into_values().collect())
    }

    pub async fn save_commands(
        &self,
        scope: CapabilityScope,
        commands: &[CommandSpec],
    ) -> Result<(), String> {
        let path = self.base_dir(scope)?.join("commands.json");
        let normalized: Vec<CommandSpec> = commands
            .iter()
            .cloned()
            .map(|mut c| {
                c.scope = scope;
                c
            })
            .collect();
        let bytes = serde_json::to_vec_pretty(&normalized)
            .map_err(|e| format!("Failed to serialize commands.json: {e}"))?;
        atomic_write_bytes(&path, &bytes).await
    }

    pub async fn list_hooks(&self) -> Result<Vec<HookSpec>, String> {
        let mut all = Vec::new();

        if let Some(global_dir) = &self.global_zcode_dir {
            let global_hooks: Vec<HookSpec> =
                read_json_list_or_wrapped(&global_dir.join("hooks.json"), "hooks").await?;
            for mut h in global_hooks {
                h.scope = CapabilityScope::Global;
                all.push(h);
            }
        }

        let ws_hooks: Vec<HookSpec> =
            read_json_list_or_wrapped(&self.workspace_zcode_dir.join("hooks.json"), "hooks")
                .await?;
        for mut h in ws_hooks {
            h.scope = CapabilityScope::Workspace;
            all.push(h);
        }

        Ok(all)
    }

    pub async fn save_hooks(
        &self,
        scope: CapabilityScope,
        hooks: &[HookSpec],
    ) -> Result<(), String> {
        let path = self.base_dir(scope)?.join("hooks.json");
        let normalized: Vec<HookSpec> = hooks
            .iter()
            .cloned()
            .map(|mut h| {
                h.scope = scope;
                h
            })
            .collect();
        let bytes = serde_json::to_vec_pretty(&normalized)
            .map_err(|e| format!("Failed to serialize hooks.json: {e}"))?;
        atomic_write_bytes(&path, &bytes).await
    }

    pub async fn list_memories(&self) -> Result<Vec<MemoryEntry>, String> {
        let mem_dir = self.workspace_zcode_dir.join("memory");
        let mut rd = match tokio::fs::read_dir(&mem_dir).await {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(format!(
                    "Failed to read memory directory '{}': {e}",
                    mem_dir.display()
                ));
            }
        };

        let mut entries = BTreeMap::new();
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| format!("Error iterating memory directory: {e}"))?
        {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()).map(String::from) else {
                continue;
            };
            let content = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| format!("Failed to read memory file '{}': {e}", path.display()))?;
            entries.insert(
                fname.clone(),
                MemoryEntry {
                    file_name: fname,
                    content,
                    path,
                },
            );
        }

        Ok(entries.into_values().collect())
    }

    pub async fn write_memory(&self, name: &str, content: &str) -> Result<MemoryEntry, String> {
        let file_name = normalize_markdown_filename(name)?;
        let mem_dir = self.workspace_zcode_dir.join("memory");
        let path = mem_dir.join(&file_name);
        atomic_write_bytes(&path, content.as_bytes()).await?;
        Ok(MemoryEntry {
            file_name,
            content: content.to_string(),
            path,
        })
    }

    pub async fn delete_memory(&self, name: &str) -> Result<bool, String> {
        let file_name = normalize_markdown_filename(name)?;
        let path = self.workspace_zcode_dir.join("memory").join(file_name);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!(
                "Failed to delete memory file '{}': {e}",
                path.display()
            )),
        }
    }

    pub async fn build_system_context(&self, user_prompt: &str, memory_enabled: bool) -> String {
        self.build_system_context_with_disabled(user_prompt, memory_enabled, &HashSet::new())
            .await
    }

    /// 3-tier Progressive Disclosure system context builder:
    /// - Tier 1: compact catalog of enabled skills (`name | <=140-char desc | abs path`, ~60-80B/skill)
    /// - Tier 2: full `SKILL.md` body injected for explicit `@skill` or `$skill` mentions
    /// - Tier 3: 1-line instruction for the model to call `read_file` on a matching skill path
    pub async fn build_system_context_with_disabled(
        &self,
        user_prompt: &str,
        memory_enabled: bool,
        disabled_skills: &HashSet<String>,
    ) -> String {
        let mut mentioned_skills = extract_prefixed_tokens(user_prompt, '$');
        for tok in extract_prefixed_tokens(user_prompt, '@') {
            if !mentioned_skills.iter().any(|existing| existing.eq_ignore_ascii_case(&tok)) {
                mentioned_skills.push(tok);
            }
        }
        let mentioned_cmds = extract_prefixed_tokens(user_prompt, '/');

        let mut sections: Vec<String> = Vec::new();

        if !mentioned_cmds.is_empty() {
            if let Ok(all_cmds) = self.list_commands().await {
                for token in &mentioned_cmds {
                    if let Some(cmd) = all_cmds.iter().find(|c| {
                        c.name.eq_ignore_ascii_case(token) || c.id.eq_ignore_ascii_case(token)
                    }) {
                        sections.push(format!(
                            "<command name=\"/{}\">\n{}\n</command>",
                            cmd.name,
                            cmd.prompt.trim()
                        ));
                    }
                }
            }
        }

        if let Ok(all_skills) = self.list_skills().await {
            let enabled_skills: Vec<SkillSpec> = all_skills
                .into_iter()
                .filter(|s| !is_skill_disabled(s, disabled_skills))
                .collect();

            // Tier 1 + Tier 3: compact index (~60-80 bytes/skill) + read_file instruction
            if !enabled_skills.is_empty() {
                let mut catalog = String::from(
                    "<skills_catalog>\nIf a task matches a skill below, call `read_file` on its path before acting.\n",
                );
                for skill in &enabled_skills {
                    let short_desc = compact_single_line(&skill.description, 140);
                    catalog.push_str(&format!(
                        "- {} [{}] | {} | {}\n",
                        skill.name,
                        skill.source.as_str(),
                        short_desc,
                        skill.path.display()
                    ));
                }
                catalog.push_str("</skills_catalog>");
                sections.push(catalog);
            }

            // Tier 2: explicit @skill / $skill mention injects full SKILL.md body
            if !mentioned_skills.is_empty() {
                for token in &mentioned_skills {
                    if let Some(skill) = enabled_skills.iter().find(|s| {
                        s.name.eq_ignore_ascii_case(token) || s.slug.eq_ignore_ascii_case(token)
                    }) {
                        sections.push(format!(
                            "<skill name=\"${}\" source=\"{}\" path=\"{}\" description=\"{}\">\n{}\n</skill>",
                            skill.name,
                            skill.source.as_str(),
                            skill.path.display(),
                            skill.description,
                            skill.body.trim()
                        ));
                    }
                }
            }
        }

        if memory_enabled {
            if let Ok(memories) = self.list_memories().await {
                for mem in memories {
                    let trimmed = mem.content.trim();
                    if !trimmed.is_empty() {
                        sections.push(format!(
                            "<memory file=\"{}\">\n{}\n</memory>",
                            mem.file_name, trimmed
                        ));
                    }
                }
            }
        }

        if sections.is_empty() {
            return String::new();
        }

        let mut assembled = String::new();
        for section in sections {
            if assembled.len() >= MAX_SYSTEM_CONTEXT_BYTES {
                break;
            }
            if !assembled.is_empty() {
                if assembled.len() + 2 > MAX_SYSTEM_CONTEXT_BYTES {
                    break;
                }
                assembled.push_str("\n\n");
            }
            let remaining = MAX_SYSTEM_CONTEXT_BYTES - assembled.len();
            if section.len() <= remaining {
                assembled.push_str(&section);
            } else {
                let truncated = truncate_utf8_at_boundary(&section, remaining);
                assembled.push_str(truncated);
                break;
            }
        }

        assembled
    }

    pub async fn run_hooks(
        &self,
        event: HookEvent,
        tool_name: Option<&str>,
        payload_json: &Value,
        cwd: &Path,
        timeout: Duration,
    ) -> Vec<HookRunResult> {
        let Ok(hooks) = self.list_hooks().await else {
            return Vec::new();
        };

        let matching: Vec<HookSpec> = hooks
            .into_iter()
            .filter(|h| h.enabled && h.event == event && matches_hook_filter(&h.matcher, tool_name))
            .collect();

        if matching.is_empty() {
            return Vec::new();
        }

        let payload_bytes = serde_json::to_vec(payload_json).unwrap_or_else(|_| b"{}".to_vec());
        let mut results = Vec::with_capacity(matching.len());

        for hook in matching {
            let res = execute_single_hook(&hook, tool_name, &payload_bytes, cwd, timeout).await;
            let should_stop = res.blocked;
            results.push(res);
            if should_stop {
                break;
            }
        }

        results
    }
}

pub fn is_skill_disabled(skill: &SkillSpec, disabled_skills: &HashSet<String>) -> bool {
    if disabled_skills.is_empty() {
        return false;
    }
    let scope_str = match skill.scope {
        CapabilityScope::Workspace => "workspace",
        CapabilityScope::Global => "user",
    };
    let candidates = [
        format!("{}:{}", skill.source.as_str(), skill.slug),
        format!("{scope_str}:{}", skill.slug),
        skill.slug.clone(),
        skill.name.clone(),
    ];
    candidates.iter().any(|cand| {
        disabled_skills
            .iter()
            .any(|d| d.eq_ignore_ascii_case(cand))
    })
}

fn compact_single_line(text: &str, max_chars: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        return single;
    }
    let mut out: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn parse_skill_markdown(
    slug: &str,
    raw: &str,
    scope: CapabilityScope,
    path: PathBuf,
) -> SkillSpec {
    let source = match scope {
        CapabilityScope::Workspace => SkillSource::Workspace,
        CapabilityScope::Global => SkillSource::Zcode,
    };
    parse_skill_markdown_with_source(slug, raw, scope, source, path)
}

pub fn parse_skill_markdown_with_source(
    slug: &str,
    raw: &str,
    scope: CapabilityScope,
    source: SkillSource,
    path: PathBuf,
) -> SkillSpec {
    let normalized = raw.replace("\r\n", "\n");
    let mut name = slug.to_string();
    let mut description = String::new();
    let mut body = normalized.trim().to_string();

    if let Some(after_open) = normalized.strip_prefix("---\n") {
        if let Some(end_idx) = after_open.find("\n---\n") {
            let frontmatter = &after_open[..end_idx];
            body = after_open[end_idx + 5..].trim().to_string();

            for line in frontmatter.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    let key = k.trim();
                    let val = unquote_yaml_scalar(v.trim());
                    match key {
                        "name" if !val.is_empty() => name = val,
                        "description" => description = val,
                        _ => {}
                    }
                }
            }
        }
    }

    SkillSpec {
        slug: slug.to_string(),
        name,
        description,
        body,
        scope,
        source,
        read_only: source.is_read_only(),
        path,
    }
}

fn unquote_yaml_scalar(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn yaml_quote_if_needed(s: &str) -> String {
    if s.is_empty() || s.contains(':') || s.contains('#') || s.contains('\n') {
        let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        s.to_string()
    }
}

async fn load_skills_from_root(
    skills_root: &Path,
    scope: CapabilityScope,
    source: SkillSource,
) -> Result<Vec<SkillSpec>, String> {
    let mut rd = match tokio::fs::read_dir(skills_root).await {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "Failed to read skills dir '{}': {e}",
                skills_root.display()
            ));
        }
    };

    let mut out = Vec::new();
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| format!("Error scanning skills dir: {e}"))?
    {
        let dir_path = entry.path();
        let Ok(ft) = entry.file_type().await else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let Some(slug) = dir_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let skill_md = dir_path.join("SKILL.md");
        match tokio::fs::read_to_string(&skill_md).await {
            Ok(raw) => out.push(parse_skill_markdown_with_source(
                slug, &raw, scope, source, skill_md,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "Failed to read skill file '{}': {e}",
                    skill_md.display()
                ));
            }
        }
    }

    Ok(out)
}

async fn read_json_list_or_wrapped<T>(path: &Path, wrapper_key: &str) -> Result<Vec<T>, String>
where
    T: for<'de> Deserialize<'de>,
{
    let raw = match tokio::fs::read_to_string(path).await {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("Failed reading '{}': {e}", path.display())),
    };

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("Invalid JSON in '{}': {e}", path.display()))?;

    if val.is_array() {
        serde_json::from_value(val)
            .map_err(|e| format!("Failed parsing items in '{}': {e}", path.display()))
    } else if let Some(arr) = val.get(wrapper_key) {
        serde_json::from_value(arr.clone()).map_err(|e| {
            format!(
                "Failed parsing '{wrapper_key}' array in '{}': {e}",
                path.display()
            )
        })
    } else {
        Err(format!(
            "Expected JSON array or '{{\"{wrapper_key}\": [...]}}' in '{}'",
            path.display()
        ))
    }
}

async fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Invalid target path '{}'", path.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| format!("Failed to create directory '{}': {e}", parent.display()))?;

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("zcode.dat");
    let tmp_path = parent.join(format!(".{base_name}.tmp.{pid}.{nonce}"));

    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| format!("Failed creating temp file '{}': {e}", tmp_path.display()))?;

    if let Err(e) = file.write_all(bytes).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(format!("Failed writing temp file '{}': {e}", tmp_path.display()));
    }
    if let Err(e) = file.sync_all().await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(format!("Failed syncing temp file '{}': {e}", tmp_path.display()));
    }
    drop(file);

    if let Err(e) = tokio::fs::rename(&tmp_path, path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(format!(
            "Failed atomically renaming to '{}': {e}",
            path.display()
        ));
    }
    Ok(())
}

fn sanitize_slug(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err(format!("Invalid capability slug '{raw}'"));
    }
    let valid = trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid {
        return Err(format!(
            "Slug '{raw}' may only contain ASCII letters, digits, '-', '_', '.'"
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_markdown_filename(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    let without_ext = trimmed.strip_suffix(".md").unwrap_or(trimmed);
    let clean = sanitize_slug(without_ext)?;
    Ok(format!("{clean}.md"))
}

pub fn extract_prefixed_tokens(prompt: &str, prefix: char) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let chars: Vec<(usize, char)> = prompt.char_indices().collect();

    let mut i = 0;
    while i < chars.len() {
        let (_, ch) = chars[i];
        let prev_ok = if i == 0 {
            true
        } else {
            let prev = chars[i - 1].1;
            prev.is_whitespace() || matches!(prev, '(' | '[' | '{' | '"' | '\'')
        };

        if ch == prefix && prev_ok {
            let mut j = i + 1;
            let mut token = String::new();
            while j < chars.len() {
                let c = chars[j].1;
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    token.push(c);
                    j += 1;
                } else {
                    break;
                }
            }

            let followed_by_slash = j < chars.len() && chars[j].1 == '/';
            if !token.is_empty() && !(prefix == '/' && followed_by_slash) {
                let lower = token.to_ascii_lowercase();
                if seen.insert(lower) {
                    found.push(token);
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }

    found
}

fn truncate_utf8_at_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn matches_hook_filter(matcher: &str, tool_name: Option<&str>) -> bool {
    let trimmed = matcher.trim();
    if trimmed.is_empty() || trimmed == "*" || trimmed == ".*" {
        return true;
    }

    let Some(target) = tool_name else {
        return false;
    };

    let stripped = trimmed.strip_prefix('^').unwrap_or(trimmed);
    let stripped = stripped.strip_suffix('$').unwrap_or(stripped);

    for raw_part in stripped.split('|') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let normalized_glob = part.replace(".*", "*");
        if wildcard_match(&normalized_glob, target) {
            return true;
        }
    }

    false
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s_idx) = star_idx {
            pi = s_idx + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

async fn execute_single_hook(
    hook: &HookSpec,
    tool_name: Option<&str>,
    payload_bytes: &[u8],
    cwd: &Path,
    timeout: Duration,
) -> HookRunResult {
    let mut cmd = if cfg!(windows) {
        let mut c = crate::background_command("cmd");
        c.arg("/C").arg(&hook.command);
        c
    } else {
        let mut c = crate::background_command("sh");
        c.arg("-c").arg(&hook.command);
        c
    };

    cmd.current_dir(cwd)
        .env("ZCODE_HOOK_EVENT", hook.event.as_str())
        .env("ZCODE_HOOK_ID", &hook.id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(t) = tool_name {
        cmd.env("ZCODE_TOOL_NAME", t);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return HookRunResult {
                hook_id: hook.id.clone(),
                event: hook.event,
                command: hook.command.clone(),
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("Failed to spawn hook process: {e}"),
                timed_out: false,
                blocked: false,
            };
        }
    };

    let stdout_task = child
        .stdout
        .take()
        .map(|s| tokio::spawn(read_stream_capped(s, MAX_HOOK_OUTPUT_BYTES)));
    let stderr_task = child
        .stderr
        .take()
        .map(|s| tokio::spawn(read_stream_capped(s, MAX_HOOK_OUTPUT_BYTES)));

    let payload_owned = payload_bytes.to_vec();
    let mut stdin_pipe = child.stdin.take();
    let stdin_task = tokio::spawn(async move {
        if let Some(mut pipe) = stdin_pipe.take() {
            let _ = pipe.write_all(&payload_owned).await;
            let _ = pipe.shutdown().await;
        }
    });

    let wait_res = tokio::time::timeout(timeout, async {
        let _ = stdin_task.await;
        child.wait().await
    })
    .await;

    let (exit_code, timed_out) = match wait_res {
        Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
        Ok(Err(e)) => {
            return HookRunResult {
                hook_id: hook.id.clone(),
                event: hook.event,
                command: hook.command.clone(),
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("Failed waiting for hook process: {e}"),
                timed_out: false,
                blocked: false,
            };
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            (-1, true)
        }
    };

    let stdout = match stdout_task {
        Some(h) => match tokio::time::timeout(Duration::from_secs(1), h).await {
            Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            _ => String::new(),
        },
        None => String::new(),
    };

    let stderr = match stderr_task {
        Some(h) => match tokio::time::timeout(Duration::from_secs(1), h).await {
            Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            _ => String::new(),
        },
        None => String::new(),
    };

    let blocked = hook.event == HookEvent::PreToolUse && !timed_out && exit_code == 2;

    HookRunResult {
        hook_id: hook.id.clone(),
        event: hook.event,
        command: hook.command.clone(),
        exit_code,
        stdout,
        stderr,
        timed_out,
        blocked,
    }
}

async fn read_stream_capped<R>(mut reader: R, cap: usize) -> Vec<u8>
where
    R: AsyncRead + Unpin,
{
    let mut out = Vec::with_capacity(cap.min(4096));
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = (cap - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use serde_json::json;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("zcode_caps_test_{label}_{nanos}"))
    }

    #[tokio::test]
    async fn skills_commands_memory_and_24kb_context_limit() {
        let root = unique_temp_dir("ctx");
        let ws_root = root.join("project");
        let global_zcode = root.join("global_zcode");
        let store = CapabilitiesStore::new(ws_root.clone(), Some(global_zcode));

        assert!(store
            .save_skill(
                CapabilityScope::Global,
                "rust-pro",
                "rust-pro",
                "Global Rust",
                "Global guidelines"
            )
            .await
            .is_ok());
        assert!(store
            .save_skill(
                CapabilityScope::Workspace,
                "rust-pro",
                "rust-pro",
                "Workspace Rust 2024",
                "Never use unwrap() in production."
            )
            .await
            .is_ok());

        let skills = store.list_skills().await.unwrap_or_default();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "Workspace Rust 2024");

        let cmds = vec![CommandSpec {
            id: "cmd-review".to_string(),
            name: "review".to_string(),
            description: "Code review".to_string(),
            arg_hint: Some("<file>".to_string()),
            prompt: "Perform strict security & concurrency review.".to_string(),
            scope: CapabilityScope::Workspace,
        }];
        assert!(store
            .save_commands(CapabilityScope::Workspace, &cmds)
            .await
            .is_ok());

        let huge_note = "Архитектурная заметка. ".repeat(1500);
        assert!(store.write_memory("architecture", &huge_note).await.is_ok());

        let ctx = store
            .build_system_context(
                "Пожалуйста, запусти /review с учётом $rust-pro для /etc/hosts",
                true,
            )
            .await;

        assert!(ctx.contains("Perform strict security & concurrency review."));
        assert!(ctx.contains("Never use unwrap() in production."));
        assert!(ctx.contains("<memory file=\"architecture.md\">"));
        assert!(ctx.len() <= MAX_SYSTEM_CONTEXT_BYTES);

        assert_eq!(store.delete_memory("architecture.md").await, Ok(true));
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[test]
    fn hook_matcher_supports_pipes_wildcards_and_stop() {
        assert!(matches_hook_filter("", None));
        assert!(matches_hook_filter("*", None));
        assert!(matches_hook_filter("run_command|edit_file", Some("edit_file")));
        assert!(matches_hook_filter("run_command|edit_file", Some("run_command")));
        assert!(!matches_hook_filter("run_command|edit_file", Some("read_file")));
        assert!(matches_hook_filter(
            "mcp__github__*",
            Some("mcp__github__create_pr")
        ));
        assert!(!matches_hook_filter("run_command", None));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_hooks_executes_matching_passes_stdin_and_detects_blocking() {
        let root = unique_temp_dir("hooks");
        let ws_root = root.join("project");
        let _ = tokio::fs::create_dir_all(&ws_root).await;
        let store = CapabilitiesStore::new(ws_root.clone(), None);

        let hooks = vec![
            HookSpec {
                id: "audit-edit".to_string(),
                event: HookEvent::PreToolUse,
                matcher: "run_command|edit_file".to_string(),
                command: "cat; printf ' tool=%s' \"$ZCODE_TOOL_NAME\"".to_string(),
                enabled: true,
                scope: CapabilityScope::Workspace,
            },
            HookSpec {
                id: "guard-block".to_string(),
                event: HookEvent::PreToolUse,
                matcher: "delete_file".to_string(),
                command: "echo 'deletion forbidden' >&2; exit 2".to_string(),
                enabled: true,
                scope: CapabilityScope::Workspace,
            },
            HookSpec {
                id: "disabled-hook".to_string(),
                event: HookEvent::PreToolUse,
                matcher: "*".to_string(),
                command: "echo should_not_run".to_string(),
                enabled: false,
                scope: CapabilityScope::Workspace,
            },
        ];

        assert!(store
            .save_hooks(CapabilityScope::Workspace, &hooks)
            .await
            .is_ok());

        let payload = json!({"path": "src/lib.rs"});
        let edit_results = store
            .run_hooks(
                HookEvent::PreToolUse,
                Some("edit_file"),
                &payload,
                &ws_root,
                Duration::from_secs(3),
            )
            .await;

        assert_eq!(edit_results.len(), 1);
        assert_eq!(edit_results[0].exit_code, 0);
        assert!(!edit_results[0].blocked);
        assert!(edit_results[0].stdout.contains("\"src/lib.rs\""));
        assert!(edit_results[0].stdout.contains("tool=edit_file"));

        let block_results = store
            .run_hooks(
                HookEvent::PreToolUse,
                Some("delete_file"),
                &payload,
                &ws_root,
                Duration::from_secs(3),
            )
            .await;

        assert_eq!(block_results.len(), 1);
        assert_eq!(block_results[0].exit_code, 2);
        assert!(block_results[0].blocked);
        assert!(block_results[0].stderr.contains("deletion forbidden"));

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn four_tier_priority_disabled_and_progressive_disclosure() {
        let root = std::env::temp_dir().join(format!(
            "zcode_skills_v2_test_{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&root).await;
        let ws = root.join("ws");
        let zcode_global = root.join("zcode_global");
        let agents_skills = root.join("agents_skills");
        let claude_skills = root.join("claude_skills");

        for (dir, body) in [
            (claude_skills.join("shared"), "---\nname: shared\ndescription: from claude\n---\nCLAUDE_BODY"),
            (agents_skills.join("shared"), "---\nname: shared\ndescription: from agents\n---\nAGENTS_BODY"),
            (agents_skills.join("only-agents"), "---\nname: only-agents\ndescription: agents helper\n---\nAGENTS_SECRET_BODY"),
            (claude_skills.join("only-claude"), "---\nname: only-claude\ndescription: claude helper\n---\nCLAUDE_SECRET_BODY"),
            (zcode_global.join("skills").join("shared"), "---\nname: shared\ndescription: from zcode\n---\nZCODE_BODY"),
        ] {
            tokio::fs::create_dir_all(&dir).await.unwrap();
            tokio::fs::write(dir.join("SKILL.md"), body).await.unwrap();
        }

        let store = CapabilitiesStore::new(ws.clone(), Some(zcode_global.clone()))
            .with_readonly_skill_roots(vec![
                (SkillSource::Claude, claude_skills.clone()),
                (SkillSource::Agents, agents_skills.clone()),
            ]);

        let list = store.list_skills().await.unwrap();
        assert_eq!(list.len(), 3);
        let shared = list.iter().find(|s| s.slug == "shared").unwrap();
        assert_eq!(shared.source, SkillSource::Zcode);
        assert!(!shared.read_only);
        assert_eq!(shared.description, "from zcode");

        let only_agents = list.iter().find(|s| s.slug == "only-agents").unwrap();
        assert_eq!(only_agents.source, SkillSource::Agents);
        assert!(only_agents.read_only);

        // Tier 1: catalog only, no full body leaked unless explicitly mentioned
        let mut disabled = HashSet::new();
        disabled.insert("claude:only-claude".to_string());
        let ctx_plain = store
            .build_system_context_with_disabled("just a normal question", false, &disabled)
            .await;
        assert!(ctx_plain.contains("<skills_catalog>"));
        assert!(ctx_plain.contains("only-agents"));
        assert!(!ctx_plain.contains("only-claude"));
        assert!(!ctx_plain.contains("AGENTS_SECRET_BODY"));

        // Tier 2: explicit @only-agents injects full body
        let ctx_at = store
            .build_system_context_with_disabled("please use @only-agents here", false, &disabled)
            .await;
        assert!(ctx_at.contains("AGENTS_SECRET_BODY"));
        assert!(!ctx_at.contains("CLAUDE_SECRET_BODY"));

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[test]
    fn github_skill_url_resolver_handles_formats_and_blocks_traversal() {
        let (urls, slug) = resolve_github_skill_urls("owner/my-skill").unwrap();
        assert_eq!(slug, "my-skill");
        assert!(urls[0].contains("raw.githubusercontent.com/owner/my-skill/main/SKILL.md"));

        let (urls2, slug2) =
            resolve_github_skill_urls("https://github.com/acme/skills/tree/main/rust-lint").unwrap();
        assert_eq!(slug2, "rust-lint");
        assert_eq!(
            urls2[0],
            "https://raw.githubusercontent.com/acme/skills/main/rust-lint/SKILL.md"
        );

        assert!(resolve_github_skill_urls("owner/repo/../../etc/passwd").is_err());
        assert!(resolve_github_skill_urls("https://evil.example.com/SKILL.md").is_err());
    }
}

pub const MAX_GITHUB_SKILL_BYTES: usize = 2 * 1024 * 1024;

/// Resolves a GitHub skill reference (`owner/repo`, `owner/repo/subpath`,
/// `https://github.com/...`, or `https://raw.githubusercontent.com/.../SKILL.md`)
/// into candidate raw URLs + a safe sanitized slug, rejecting Path Traversal.
pub fn resolve_github_skill_urls(input: &str) -> Result<(Vec<String>, String), String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Empty GitHub skill reference".to_string());
    }
    if trimmed.contains("..") || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return Err("Invalid path traversal or control characters in skill reference".to_string());
    }

    if let Some(rest) = trimmed.strip_prefix("https://raw.githubusercontent.com/") {
        if !rest.ends_with("SKILL.md") {
            return Err("Raw GitHub URL must point to a SKILL.md file".to_string());
        }
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() < 4 {
            return Err("Invalid raw.githubusercontent.com URL".to_string());
        }
        let inferred = segs[segs.len() - 2];
        let slug = sanitize_slug(inferred)?;
        return Ok((vec![trimmed.to_string()], slug));
    }

    let path_part = if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest.trim_matches('/')
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Err("Only github.com and raw.githubusercontent.com URLs are allowed".to_string());
    } else {
        trimmed.trim_matches('/')
    };

    let segs: Vec<&str> = path_part.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return Err("Expected 'owner/repo' or GitHub URL".to_string());
    }
    let owner = segs[0];
    let repo = segs[1].trim_end_matches(".git");

    if segs.len() >= 4 && (segs[2] == "blob" || segs[2] == "tree") {
        let branch = segs[3];
        let tail = &segs[4..];
        let joined = tail.join("/");
        let (raw_path, slug_src) = if joined.ends_with("SKILL.md") {
            let parent = tail.get(tail.len().saturating_sub(2)).copied().unwrap_or(repo);
            (joined, parent)
        } else if joined.is_empty() {
            ("SKILL.md".to_string(), repo)
        } else {
            (format!("{joined}/SKILL.md"), *tail.last().unwrap_or(&repo))
        };
        let slug = sanitize_slug(slug_src)?;
        return Ok((
            vec![format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{raw_path}")],
            slug,
        ));
    }

    let subpath = segs[2..].join("/");
    let slug_src = if segs.len() > 2 {
        *segs.last().unwrap_or(&repo)
    } else {
        repo
    };
    let slug = sanitize_slug(slug_src)?;
    let suffix = if subpath.is_empty() {
        "SKILL.md".to_string()
    } else if subpath.ends_with("SKILL.md") {
        subpath
    } else {
        format!("{subpath}/SKILL.md")
    };
    Ok((
        vec![
            format!("https://raw.githubusercontent.com/{owner}/{repo}/main/{suffix}"),
            format!("https://raw.githubusercontent.com/{owner}/{repo}/master/{suffix}"),
        ],
        slug,
    ))
}

/// Safely downloads a `SKILL.md` from GitHub (<= 2 MB) and saves it strictly into
/// `~/.zcode/skills/<sanitized-slug>/SKILL.md`.
pub async fn install_skill_from_github(
    store: &CapabilitiesStore,
    reference: &str,
    slug_override: Option<&str>,
) -> Result<SkillSpec, String> {
    let (urls, default_slug) = resolve_github_skill_urls(reference)?;
    let target_slug = match slug_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => sanitize_slug(custom)?,
        None => default_slug,
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("zcode-desktop/0.2.0")
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

    let mut last_err = String::from("No GitHub URLs resolved");
    for url in &urls {
        let resp = match client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("Request failed for {url}: {e}");
                continue;
            }
        };
        if !resp.status().is_success() {
            last_err = format!("HTTP {} for {url}", resp.status().as_u16());
            continue;
        }
        if let Some(len) = resp.content_length() {
            if len as usize > MAX_GITHUB_SKILL_BYTES {
                return Err(format!(
                    "Skill file exceeds {} MB size limit",
                    MAX_GITHUB_SKILL_BYTES / (1024 * 1024)
                ));
            }
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Failed reading response body: {e}"))?;
        if bytes.len() > MAX_GITHUB_SKILL_BYTES {
            return Err(format!(
                "Skill file exceeds {} MB size limit",
                MAX_GITHUB_SKILL_BYTES / (1024 * 1024)
            ));
        }
        let raw = String::from_utf8(bytes.to_vec())
            .map_err(|_| "Downloaded SKILL.md is not valid UTF-8".to_string())?;
        let parsed = parse_skill_markdown(
            &target_slug,
            &raw,
            CapabilityScope::Global,
            PathBuf::new(),
        );
        return store
            .save_skill(
                CapabilityScope::Global,
                &target_slug,
                &parsed.name,
                &parsed.description,
                &parsed.body,
            )
            .await;
    }

    Err(format!("Failed to install skill from GitHub: {last_err}"))
}
