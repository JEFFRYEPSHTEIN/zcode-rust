//! Live `settings-sync` RPC channel for the Migration Wizard:
//! discovers and imports skills, slash-commands, MCP servers, and
//! `~/.claude/CLAUDE.md` -> `~/.zcode/AGENTS.md` from external agent directories.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if cfg!(windows) {
                PathBuf::from("C:\\Users\\Public")
            } else {
                PathBuf::from("/root")
            }
        })
}

fn first_arg(arg: &Value) -> &Value {
    arg.as_array()
        .and_then(|arr| arr.first())
        .unwrap_or(arg)
}

fn resolve_workspace(arg: &Value, default_workspace: &Path) -> PathBuf {
    first_arg(arg)
        .get("workspacePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_workspace.to_path_buf())
}

fn existing_skill_names(zcode_skills_dir: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(entries) = fs::read_dir(zcode_skills_dir) else {
        return set;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with('.') {
            set.insert(name);
        }
    }
    set
}

fn existing_command_names(zcode_cmds_dir: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(entries) = fs::read_dir(zcode_cmds_dir) else {
        return set;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("md")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            set.insert(stem.to_string());
        }
    }
    set
}

fn read_mcp_server_names(path: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let map = val
        .get("mcpServers")
        .and_then(Value::as_object)
        .or_else(|| val.get("mcp_servers").and_then(Value::as_object))
        .or_else(|| val.get("servers").and_then(Value::as_object));
    match map {
        Some(obj) => obj.keys().cloned().collect(),
        None => Vec::new(),
    }
}

fn scan_skills_root(root: &Path, existing: &HashSet<String>) -> Vec<Value> {
    let mut items = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return items;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let exists = existing.contains(&name);
        let mut obj = json!({
            "name": name,
            "path": path.to_string_lossy(),
            "importable": !exists,
        });
        if exists {
            obj["skipReason"] = json!("sameNameExists");
        }
        items.push(obj);
    }
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    items
}

fn scan_commands_root(root: &Path, existing: &HashSet<String>) -> Vec<Value> {
    let mut items = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return items;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let exists = existing.contains(name);
        let desc = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| {
                raw.lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with("---") && !l.starts_with('#'))
                    .map(|l| l.chars().take(120).collect::<String>())
            });
        let mut obj = json!({
            "name": name,
            "path": path.to_string_lossy(),
            "importable": !exists,
        });
        if let Some(d) = desc {
            obj["description"] = json!(d);
        }
        if exists {
            obj["skipReason"] = json!("sameNameExists");
        }
        items.push(obj);
    }
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    items
}

fn scan_mcp_file(path: &Path, existing: &HashSet<String>) -> Vec<Value> {
    let mut names = read_mcp_server_names(path);
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let exists = existing.contains(&name);
            let mut obj = json!({
                "name": name,
                "path": format!("{}#{}", path.to_string_lossy(), name),
                "importable": !exists,
            });
            if exists {
                obj["skipReason"] = json!("sameNameExists");
            }
            obj
        })
        .collect()
}

fn build_category_summary(
    category: &str,
    roots: Vec<(&'static str, PathBuf, Vec<Value>)>,
    field_key: &'static str,
) -> Option<Value> {
    let mut source_roots = Vec::new();
    let mut source_paths = Vec::new();
    let mut total_discovered = 0usize;
    let mut total_importable = 0usize;
    let mut total_skipped = 0usize;

    for (scope, root_path, items) in roots {
        if items.is_empty() {
            continue;
        }
        let discovered = items.len();
        let importable = items
            .iter()
            .filter(|i| i.get("importable").and_then(Value::as_bool) == Some(true))
            .count();
        let skipped = discovered.saturating_sub(importable);
        total_discovered += discovered;
        total_importable += importable;
        total_skipped += skipped;
        let path_str = root_path.to_string_lossy().to_string();
        source_paths.push(path_str.clone());
        let mut root_obj = json!({
            "scope": scope,
            "path": path_str,
            "discoveredCount": discovered,
            "importableCount": importable,
            "skippedCount": skipped,
        });
        root_obj[field_key] = Value::Array(items);
        source_roots.push(root_obj);
    }

    if total_discovered == 0 {
        return None;
    }

    Some(json!({
        "category": category,
        "discoveredCount": total_discovered,
        "importableCount": total_importable,
        "skippedCount": total_skipped,
        "sourcePaths": source_paths,
        "sourceRoots": source_roots,
        "selectedByDefault": total_importable > 0,
    }))
}

fn detect_with_home(home: &Path, workspace: &Path, requested_categories: Option<&HashSet<String>>) -> Value {
    let want = |cat: &str| {
        requested_categories
            .map(|set| set.is_empty() || set.contains(cat))
            .unwrap_or(true)
    };

    let zcode_global = home.join(".zcode");
    let existing_skills = existing_skill_names(&zcode_global.join("skills"));
    let existing_cmds = existing_command_names(&zcode_global.join("commands"));
    let existing_mcps: HashSet<String> = read_mcp_server_names(&zcode_global.join("mcp.json"))
        .into_iter()
        .collect();

    let agent_specs: Vec<(&str, Vec<(&'static str, PathBuf)>, Vec<(&'static str, PathBuf)>, Vec<(&'static str, PathBuf)>)> = vec![
        (
            "claudeCode",
            vec![
                ("global", home.join(".claude").join("skills")),
                ("project", workspace.join(".claude").join("skills")),
            ],
            vec![
                ("global", home.join(".claude").join("commands")),
                ("project", workspace.join(".claude").join("commands")),
            ],
            vec![
                ("global", home.join(".claude.json")),
                ("global", home.join(".claude").join("settings.json")),
                ("project", workspace.join(".mcp.json")),
            ],
        ),
        (
            "agents",
            vec![
                ("global", home.join(".agents").join("skills")),
                ("project", workspace.join(".agents").join("skills")),
            ],
            vec![("global", home.join(".agents").join("commands"))],
            vec![],
        ),
        (
            "codexCli",
            vec![("global", home.join(".codex").join("skills"))],
            vec![("global", home.join(".codex").join("commands"))],
            vec![("global", home.join(".codex").join("mcp.json"))],
        ),
        (
            "openCode",
            vec![("global", home.join(".config").join("opencode").join("skills"))],
            vec![("global", home.join(".config").join("opencode").join("commands"))],
            vec![("global", home.join(".config").join("opencode").join("opencode.json"))],
        ),
    ];

    let mut agents = Vec::new();
    for (agent_id, skill_dirs, cmd_dirs, mcp_files) in agent_specs {
        let mut categories = Vec::new();

        if want("skills") {
            let roots: Vec<_> = skill_dirs
                .into_iter()
                .map(|(scope, dir)| {
                    let items = scan_skills_root(&dir, &existing_skills);
                    (scope, dir, items)
                })
                .collect();
            if let Some(cat) = build_category_summary("skills", roots, "skills") {
                categories.push(cat);
            }
        }

        if want("commands") {
            let roots: Vec<_> = cmd_dirs
                .into_iter()
                .map(|(scope, dir)| {
                    let items = scan_commands_root(&dir, &existing_cmds);
                    (scope, dir, items)
                })
                .collect();
            if let Some(cat) = build_category_summary("commands", roots, "commands") {
                categories.push(cat);
            }
        }

        if want("mcpServers") {
            let roots: Vec<_> = mcp_files
                .into_iter()
                .map(|(scope, file)| {
                    let items = scan_mcp_file(&file, &existing_mcps);
                    (scope, file, items)
                })
                .collect();
            if let Some(cat) = build_category_summary("mcpServers", roots, "mcpServers") {
                categories.push(cat);
            }
        }

        if !categories.is_empty() {
            agents.push(json!({
                "agent": agent_id,
                "discovered": true,
                "categories": categories,
            }));
        }
    }

    json!({ "agents": agents })
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn claude_agents_status_with_home(home: &Path) -> Value {
    let source = home.join(".claude").join("CLAUDE.md");
    let target = home.join(".zcode").join("AGENTS.md");
    let source_exists = source.is_file();
    let target_exists = target.is_file();
    let mut obj = json!({
        "sourcePath": source.to_string_lossy(),
        "targetPath": target.to_string_lossy(),
        "sourceExists": source_exists,
        "targetExists": target_exists,
        "supported": source_exists,
    });
    if !source_exists {
        obj["unavailableReason"] = json!("missingSource");
    }
    obj
}

fn copy_claude_agents_with_home(home: &Path, overwrite: bool) -> Result<Value, String> {
    let source = home.join(".claude").join("CLAUDE.md");
    let target = home.join(".zcode").join("AGENTS.md");
    if !source.is_file() {
        return Ok(json!({
            "sourcePath": source.to_string_lossy(),
            "targetPath": target.to_string_lossy(),
            "status": "skipped",
            "overwritten": false,
            "skippedReason": "missingSource",
        }));
    }
    let existed = target.is_file();
    if existed && !overwrite {
        return Ok(json!({
            "sourcePath": source.to_string_lossy(),
            "targetPath": target.to_string_lossy(),
            "status": "skipped",
            "overwritten": false,
            "skippedReason": "targetExists",
        }));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    fs::copy(&source, &target).map_err(|e| format!("failed to copy CLAUDE.md: {e}"))?;
    Ok(json!({
        "sourcePath": source.to_string_lossy(),
        "targetPath": target.to_string_lossy(),
        "status": "copied",
        "overwritten": existed,
    }))
}

fn import_selected_with_home(home: &Path, workspace: &Path, req: &Value) -> Value {
    let selections = req
        .get("selections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut total_ok = 0usize;
    let mut total_skipped = 0usize;
    let mut total_failed = 0usize;
    let mut task_results = Vec::new();

    for sel in selections {
        let agent = sel
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or("claudeCode");
        let category = sel
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("skills");
        let target_scope = sel
            .get("targetScope")
            .and_then(Value::as_str)
            .unwrap_or("global");
        let source_scope = sel
            .get("sourceScope")
            .and_then(Value::as_str)
            .unwrap_or("global");
        let target_base = if target_scope == "project" {
            workspace.join(".zcode")
        } else {
            home.join(".zcode")
        };

        let mut imported = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;

        match category {
            "skills" => {
                let mut skill_results = Vec::new();
                let paths = sel
                    .get("skillPaths")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for p in paths {
                    let Some(src_str) = p.as_str() else { continue };
                    let src = PathBuf::from(src_str);
                    let name = src
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if name.is_empty() || !src.is_dir() {
                        failed += 1;
                        continue;
                    }
                    let dst = target_base.join("skills").join(&name);
                    if dst.exists() {
                        skipped += 1;
                        skill_results.push(json!({
                            "name": name,
                            "path": src_str,
                            "sourceScope": source_scope,
                            "status": "skipped",
                            "skipReason": "sameNameExists",
                        }));
                    } else if copy_dir_recursive(&src, &dst).is_ok() {
                        imported += 1;
                        skill_results.push(json!({
                            "name": name,
                            "path": src_str,
                            "sourceScope": source_scope,
                            "status": "imported",
                        }));
                    } else {
                        failed += 1;
                        skill_results.push(json!({
                            "name": name,
                            "path": src_str,
                            "sourceScope": source_scope,
                            "status": "failed",
                        }));
                    }
                }
                total_ok += imported;
                total_skipped += skipped;
                total_failed += failed;
                task_results.push(json!({
                    "agent": agent,
                    "category": category,
                    "status": if failed > 0 && imported == 0 { "failed" } else if imported > 0 { "success" } else { "skipped" },
                    "importedCount": imported,
                    "skippedCount": skipped,
                    "failedCount": failed,
                    "skillResults": skill_results,
                }));
            }
            "commands" => {
                let mut command_results = Vec::new();
                let paths = sel
                    .get("commandPaths")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let dst_dir = target_base.join("commands");
                let _ = fs::create_dir_all(&dst_dir);
                for p in paths {
                    let Some(src_str) = p.as_str() else { continue };
                    let src = PathBuf::from(src_str);
                    let Some(file_name) = src.file_name() else {
                        failed += 1;
                        continue;
                    };
                    let name = src
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let dst = dst_dir.join(file_name);
                    if dst.exists() {
                        skipped += 1;
                        command_results.push(json!({
                            "name": name,
                            "path": src_str,
                            "sourceScope": source_scope,
                            "status": "skipped",
                            "skipReason": "sameNameExists",
                        }));
                    } else if fs::copy(&src, &dst).is_ok() {
                        imported += 1;
                        command_results.push(json!({
                            "name": name,
                            "path": src_str,
                            "sourceScope": source_scope,
                            "status": "imported",
                        }));
                    } else {
                        failed += 1;
                        command_results.push(json!({
                            "name": name,
                            "path": src_str,
                            "sourceScope": source_scope,
                            "status": "failed",
                        }));
                    }
                }
                total_ok += imported;
                total_skipped += skipped;
                total_failed += failed;
                task_results.push(json!({
                    "agent": agent,
                    "category": category,
                    "status": if failed > 0 && imported == 0 { "failed" } else if imported > 0 { "success" } else { "skipped" },
                    "importedCount": imported,
                    "skippedCount": skipped,
                    "failedCount": failed,
                    "commandResults": command_results,
                }));
            }
            "mcpServers" => {
                let mut mcp_results = Vec::new();
                let paths = sel
                    .get("mcpServerPaths")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mcp_target = target_base.join("mcp.json");
                let mut current_doc: Value = fs::read_to_string(&mcp_target)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!({ "mcpServers": {} }));
                if !current_doc.is_object() {
                    current_doc = json!({ "mcpServers": {} });
                }
                if current_doc.get("mcpServers").and_then(Value::as_object).is_none() {
                    current_doc["mcpServers"] = Value::Object(Map::new());
                }
                let mut changed = false;
                for p in paths {
                    let Some(spec) = p.as_str() else { continue };
                    let Some((file_part, srv_name)) = spec.rsplit_once('#') else {
                        failed += 1;
                        continue;
                    };
                    let exists = current_doc["mcpServers"]
                        .as_object()
                        .is_some_and(|m| m.contains_key(srv_name));
                    if exists {
                        skipped += 1;
                        mcp_results.push(json!({
                            "name": srv_name,
                            "path": spec,
                            "sourceScope": source_scope,
                            "status": "skipped",
                            "skipReason": "sameNameExists",
                        }));
                        continue;
                    }
                    let src_cfg = fs::read_to_string(file_part)
                        .ok()
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .and_then(|v| {
                            v.get("mcpServers")
                                .or_else(|| v.get("mcp_servers"))
                                .or_else(|| v.get("servers"))
                                .and_then(|m| m.get(srv_name))
                                .cloned()
                        });
                    if let Some(cfg) = src_cfg {
                        if let Some(map) = current_doc["mcpServers"].as_object_mut() {
                            map.insert(srv_name.to_string(), cfg);
                            changed = true;
                            imported += 1;
                            mcp_results.push(json!({
                                "name": srv_name,
                                "path": spec,
                                "sourceScope": source_scope,
                                "status": "imported",
                            }));
                        }
                    } else {
                        failed += 1;
                        mcp_results.push(json!({
                            "name": srv_name,
                            "path": spec,
                            "sourceScope": source_scope,
                            "status": "failed",
                        }));
                    }
                }
                if changed {
                    if let Some(parent) = mcp_target.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Ok(pretty) = serde_json::to_vec_pretty(&current_doc) {
                        let _ = fs::write(&mcp_target, pretty);
                    }
                }
                total_ok += imported;
                total_skipped += skipped;
                total_failed += failed;
                task_results.push(json!({
                    "agent": agent,
                    "category": category,
                    "status": if failed > 0 && imported == 0 { "failed" } else if imported > 0 { "success" } else { "skipped" },
                    "importedCount": imported,
                    "skippedCount": skipped,
                    "failedCount": failed,
                    "mcpServerResults": mcp_results,
                }));
            }
            _ => {
                task_results.push(json!({
                    "agent": agent,
                    "category": category,
                    "status": "skipped",
                    "importedCount": 0,
                    "skippedCount": 0,
                    "failedCount": 0,
                }));
            }
        }
    }

    json!({
        "successCount": total_ok,
        "skippedCount": total_skipped,
        "failedCount": total_failed,
        "taskResults": task_results,
    })
}

pub(crate) fn handle_settings_sync(
    method: &str,
    arg: &Value,
    default_workspace: &Path,
) -> Result<Value, String> {
    let home = home_dir();
    let workspace = resolve_workspace(arg, default_workspace);
    let req = first_arg(arg);
    match method {
        "getFirstRunPromptState" | "markFirstRunPromptHandled" => Ok(json!({ "handled": true })),
        "getClaudeAgentsFileMigrationStatus" => Ok(claude_agents_status_with_home(&home)),
        "copyClaudeAgentsFileToZcodeAgentsFile" => {
            let overwrite = req
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            copy_claude_agents_with_home(&home, overwrite)
        }
        "detect" => {
            let cats = req.get("categories").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<HashSet<String>>()
            });
            Ok(detect_with_home(&home, &workspace, cats.as_ref()))
        }
        "importSelected" => Ok(import_selected_with_home(&home, &workspace, req)),
        _ => Ok(json!({ "agents": [] })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_and_import_skills_commands_mcp_and_claude_md() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        let ws = dir.path().join("ws");
        fs::create_dir_all(home.join(".claude/skills/demo-skill")).unwrap();
        fs::write(home.join(".claude/skills/demo-skill/SKILL.md"), "# Demo Skill").unwrap();
        fs::create_dir_all(home.join(".claude/commands")).unwrap();
        fs::write(home.join(".claude/commands/review.md"), "Review PR thoroughly").unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{"my-mcp":{"command":"node","args":["srv.js"]}}}"#,
        )
        .unwrap();
        fs::write(home.join(".claude/CLAUDE.md"), "# My Claude Memory").unwrap();

        let status = claude_agents_status_with_home(home);
        assert_eq!(status["sourceExists"], true);
        assert_eq!(status["targetExists"], false);
        assert_eq!(status["supported"], true);

        let copied = copy_claude_agents_with_home(home, false).unwrap();
        assert_eq!(copied["status"], "copied");
        assert!(home.join(".zcode/AGENTS.md").is_file());

        let detected = detect_with_home(home, &ws, None);
        let agents = detected["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0]["agent"], "claudeCode");
        let cats = agents[0]["categories"].as_array().unwrap();
        assert_eq!(cats.len(), 3);

        let skill_path = home
            .join(".claude/skills/demo-skill")
            .to_string_lossy()
            .to_string();
        let cmd_path = home
            .join(".claude/commands/review.md")
            .to_string_lossy()
            .to_string();
        let mcp_path = format!("{}#my-mcp", home.join(".claude.json").to_string_lossy());
        let imported = import_selected_with_home(
            home,
            &ws,
            &json!({
                "selections": [
                    { "agent": "claudeCode", "category": "skills", "skillPaths": [skill_path] },
                    { "agent": "claudeCode", "category": "commands", "commandPaths": [cmd_path] },
                    { "agent": "claudeCode", "category": "mcpServers", "mcpServerPaths": [mcp_path] }
                ]
            }),
        );
        assert_eq!(imported["successCount"], 3);
        assert!(home.join(".zcode/skills/demo-skill/SKILL.md").is_file());
        assert!(home.join(".zcode/commands/review.md").is_file());
        assert!(home.join(".zcode/mcp.json").is_file());
    }
}
