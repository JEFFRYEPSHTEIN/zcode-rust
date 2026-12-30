//! Live VQL RPC handler for the `mcp-sync` channel (`IMcpSyncService`).
//!
//! Bridges the Settings MCP UI (`mcpStoreDesktop.ts`, `McpSettingsSection.tsx`) to
//! `zcode_tools::mcp_client::{McpStore, McpManager}` with:
//! - Merged global (`~/.zcode/mcp.json`) + workspace (`<workspace>/.zcode/mcp.json`) config
//! - Diff-based reload (`reload_config_diff`) so unchanged live MCP processes stay alive
//! - Live server status & tool probing (`listWorkspaceMcpServerStatuses`)
//! - Non-destructive legacy MCP import (`migrateLegacyCommonMcp`) from Claude/Cursor/Codex

use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use zcode_runtime::AgentRuntime;
use zcode_tools::mcp_client::{
    McpConfig, McpScope, McpServerConfig, McpServerStatus, McpStore, McpTransport,
};

fn first_arg(arg: &Value) -> &Value {
    arg.as_array().and_then(|a| a.first()).unwrap_or(arg)
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

fn resolve_workspace_path(arg0: &Value, default_workspace: &Path) -> PathBuf {
    arg0.get("workspacePath")
        .or_else(|| arg0.get("projectPath"))
        .or_else(|| arg0.pointer("/location/projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_workspace.to_path_buf())
}

fn server_config_to_ui_json(cfg: &McpServerConfig) -> Value {
    let mut obj = Map::new();
    match &cfg.transport {
        McpTransport::Stdio { command, args, env } => {
            obj.insert("type".into(), json!("stdio"));
            obj.insert("command".into(), json!(command));
            if !args.is_empty() {
                obj.insert("args".into(), json!(args));
            }
            if !env.is_empty() {
                obj.insert("env".into(), json!(env));
            }
        }
        McpTransport::Http { url, headers } => {
            obj.insert("type".into(), json!("http"));
            obj.insert("url".into(), json!(url));
            if !headers.is_empty() {
                obj.insert("headers".into(), json!(headers));
            }
        }
    }
    if cfg.timeout_ms != 30_000 {
        obj.insert("timeout_ms".into(), json!(cfg.timeout_ms));
    }
    Value::Object(obj)
}

fn ui_json_to_server_config(
    raw: &Value,
    enabled: bool,
    scope: McpScope,
) -> Result<McpServerConfig, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "MCP server config must be a JSON object".to_string())?;

    let raw_type = obj
        .get("type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());

    let command = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let inferred = match raw_type.as_deref() {
        Some("stdio") => "stdio",
        Some("http" | "sse" | "streamablehttp" | "streamable-http") => "http",
        None if command.is_some() => "stdio",
        None if url.is_some() => "http",
        Some(other) => return Err(format!("Unsupported MCP transport type: '{other}'")),
        None => return Err("MCP server config requires 'command' or 'url'".to_string()),
    };

    let transport = match inferred {
        "stdio" => {
            let cmd = command.ok_or_else(|| "Missing 'command' for stdio MCP server".to_string())?;
            let args: Vec<String> = obj
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut env: HashMap<String, String> = HashMap::new();
            for key in ["env", "environment"] {
                if let Some(map) = obj.get(key).and_then(Value::as_object) {
                    for (k, v) in map {
                        if let Some(s) = v.as_str() {
                            env.insert(k.clone(), s.to_owned());
                        }
                    }
                }
            }
            McpTransport::Stdio {
                command: cmd,
                args,
                env,
            }
        }
        _ => {
            let u = url.ok_or_else(|| "Missing 'url' for HTTP MCP server".to_string())?;
            let mut headers: HashMap<String, String> = HashMap::new();
            for key in ["headers", "http_headers"] {
                if let Some(map) = obj.get(key).and_then(Value::as_object) {
                    for (k, v) in map {
                        if let Some(s) = v.as_str() {
                            headers.insert(k.clone(), s.to_owned());
                        }
                    }
                }
            }
            McpTransport::Http { url: u, headers }
        }
    };

    let timeout_ms = obj
        .get("timeout_ms")
        .or_else(|| obj.get("timeoutMs"))
        .and_then(Value::as_u64)
        .unwrap_or(30_000)
        .clamp(1_000, 120_000);

    Ok(McpServerConfig {
        transport,
        timeout_ms,
        enabled,
        scope,
    })
}

fn record_to_native_json(
    name: &str,
    cfg: &McpServerConfig,
    scope_label: &str,
    file_path: &Path,
    project_path: Option<&Path>,
) -> Value {
    let mut rec = Map::new();
    rec.insert("source".into(), json!("zcodeagentmcp"));
    rec.insert("scope".into(), json!(scope_label));
    rec.insert("name".into(), json!(name));
    rec.insert("config".into(), server_config_to_ui_json(cfg));
    rec.insert("enabled".into(), json!(cfg.enabled));
    if let Some(pp) = project_path {
        rec.insert("projectPath".into(), json!(pp.to_string_lossy()));
    }
    rec.insert(
        "file".into(),
        json!({
            "format": "json",
            "filePath": file_path.to_string_lossy(),
        }),
    );
    Value::Object(rec)
}

async fn load_merged_config(workspace: &Path) -> (McpConfig, McpConfig, McpConfig, PathBuf, PathBuf) {
    let user_store = McpStore::default_user_store()
        .unwrap_or_else(|_| McpStore::new(workspace.join(".zcode").join("mcp.json")));
    let ws_store = McpStore::workspace_store(workspace);

    let user_cfg = user_store.load().await.unwrap_or_default();
    let ws_cfg = if ws_store.path() != user_store.path() {
        ws_store.load().await.unwrap_or_default()
    } else {
        McpConfig::default()
    };
    let merged = McpConfig::merge_with_workspace(user_cfg.clone(), ws_cfg.clone());
    (
        user_cfg,
        ws_cfg,
        merged,
        user_store.path().to_path_buf(),
        ws_store.path().to_path_buf(),
    )
}

fn status_to_ui_json(st: McpServerStatus) -> Value {
    let tool_names: Vec<String> = st.tools.iter().map(|t| t.original_name.clone()).collect();
    let tools_json: Vec<Value> = st
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.original_name,
                "prefixedName": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            })
        })
        .collect();
    json!({
        "name": st.name,
        "status": st.status,
        "connected": st.status == "connected",
        "enabled": st.enabled,
        "scope": match st.scope {
            McpScope::Project => "workspace",
            _ => "user",
        },
        "toolCount": tools_json.len(),
        "toolNames": tool_names,
        "tools": tools_json,
        "error": st.error,
    })
}

async fn migrate_legacy_common_mcp(runtime: Option<&AgentRuntime>, workspace: &Path) -> Result<Value, String> {
    let user_store = McpStore::default_user_store()?;
    let mut existing = user_store.load().await.unwrap_or_default();

    let Some(home) = user_home_dir() else {
        return Ok(json!({
            "servers": {},
            "totalCount": 0,
            "importedCount": 0,
            "skippedCount": 0,
        }));
    };

    let candidates = [
        home.join(".claude.json"),
        home.join(".cursor").join("mcp.json"),
        home.join(".codex").join("mcp.json"),
    ];

    let mut discovered_ui = Map::new();
    let mut source_path: Option<String> = None;
    let mut total_count = 0usize;
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;

    for cand in &candidates {
        let Ok(raw) = tokio::fs::read_to_string(cand).await else {
            continue;
        };
        let Ok(parsed) = McpStore::parse_flexible(&raw) else {
            continue;
        };
        if parsed.servers.is_empty() {
            continue;
        }
        if source_path.is_none() {
            source_path = Some(cand.to_string_lossy().into_owned());
        }
        for (name, mut cfg) in parsed.servers {
            total_count += 1;
            if existing.servers.contains_key(&name) {
                skipped_count += 1;
                continue;
            }
            cfg.scope = McpScope::User;
            discovered_ui.insert(name.clone(), server_config_to_ui_json(&cfg));
            existing.servers.insert(name, cfg);
            imported_count += 1;
        }
    }

    if imported_count > 0 {
        user_store.save(&existing).await?;
        if let Some(rt) = runtime {
            let (_, _, merged, _, _) = load_merged_config(workspace).await;
            let _ = rt.mcp().reload_config_diff(merged).await;
        }
    }

    Ok(json!({
        "servers": Value::Object(discovered_ui),
        "sourcePath": source_path,
        "totalCount": total_count,
        "importedCount": imported_count,
        "skippedCount": skipped_count,
    }))
}

/// Dispatches all `mcp-sync` VQL RPC calls.
/// Returns `Ok((response_payload, status_changed))`.
pub(crate) async fn handle_mcp_sync(
    method: &str,
    arg: &Value,
    default_workspace: &Path,
    runtime: Option<&AgentRuntime>,
) -> Result<(Value, bool), String> {
    let arg0 = first_arg(arg);
    let ws = resolve_workspace_path(arg0, default_workspace);

    match method {
        "loadMcpFromUserDirectory" => {
            let (user_cfg, ws_cfg, _, user_path, ws_path) = load_merged_config(&ws).await;
            let mut records: Vec<Value> = Vec::new();

            let mut user_names: Vec<_> = user_cfg.servers.keys().cloned().collect();
            user_names.sort();
            for name in user_names {
                if let Some(cfg) = user_cfg.servers.get(&name) {
                    records.push(record_to_native_json(&name, cfg, "user", &user_path, None));
                }
            }

            let mut ws_names: Vec<_> = ws_cfg.servers.keys().cloned().collect();
            ws_names.sort();
            for name in ws_names {
                if let Some(cfg) = ws_cfg.servers.get(&name) {
                    records.push(record_to_native_json(
                        &name,
                        cfg,
                        "workspace",
                        &ws_path,
                        Some(&ws),
                    ));
                }
            }

            Ok((json!({ "servers": records }), false))
        }

        "saveMcpToUserDirectory" => {
            let action = arg0
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("upsert");
            let name = arg0
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Missing MCP server 'name'".to_string())?;

            let is_workspace_scope = arg0
                .get("projectPath")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                || matches!(
                    arg0.pointer("/location/scope")
                        .or_else(|| arg0.get("scope"))
                        .and_then(Value::as_str),
                    Some("project" | "workspace")
                );

            let (store, scope) = if is_workspace_scope {
                (McpStore::workspace_store(&ws), McpScope::Project)
            } else {
                (McpStore::default_user_store()?, McpScope::User)
            };

            let mut cfg = store.load().await.unwrap_or_default();
            match action {
                "delete" => {
                    cfg.servers.remove(name);
                }
                "set-enabled" => {
                    let enabled = arg0
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if let Some(entry) = cfg.servers.get_mut(name) {
                        entry.enabled = enabled;
                    } else if let Some(raw_cfg) = arg0.get("config") {
                        let parsed = ui_json_to_server_config(raw_cfg, enabled, scope)?;
                        cfg.servers.insert(name.to_owned(), parsed);
                    }
                }
                _ => {
                    let enabled = arg0
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let raw_cfg = arg0
                        .get("config")
                        .ok_or_else(|| "Missing 'config' for MCP upsert".to_string())?;
                    let parsed = ui_json_to_server_config(raw_cfg, enabled, scope)?;
                    cfg.servers.insert(name.to_owned(), parsed);
                }
            }

            store.save(&cfg).await?;

            // Diff-based reload: unchanged live servers are preserved!
            if let Some(rt) = runtime {
                let (_, _, merged, _, _) = load_merged_config(&ws).await;
                let _ = rt.mcp().reload_config_diff(merged).await;
            }

            Ok((json!({ "success": true }), true))
        }

        "listWorkspaceMcpServerStatuses" => {
            let (_, _, merged, _, _) = load_merged_config(&ws).await;
            let statuses = if let Some(rt) = runtime {
                let _ = rt.mcp().reload_config_diff(merged).await;
                rt.mcp().probe_server_statuses().await
            } else {
                merged
                    .servers
                    .into_iter()
                    .map(|(name, cfg)| McpServerStatus {
                        name,
                        status: if cfg.enabled {
                            "disconnected".to_string()
                        } else {
                            "disabled".to_string()
                        },
                        enabled: cfg.enabled,
                        scope: cfg.scope,
                        tools: Vec::new(),
                        error: None,
                    })
                    .collect()
            };

            let items: Vec<Value> = statuses.into_iter().map(status_to_ui_json).collect();
            Ok((json!({ "servers": items }), false))
        }

        "setWorkspaceMcpTrust" => Ok((json!({ "ok": true, "trusted": true }), false)),

        "migrateLegacyCommonMcp" => {
            let res = migrate_legacy_common_mcp(runtime, &ws).await?;
            let changed = res
                .get("importedCount")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0;
            Ok((res, changed))
        }

        "exportData" => {
            let (user_cfg, _, _, _, _) = load_merged_config(&ws).await;
            let mut servers = Map::new();
            for (name, cfg) in &user_cfg.servers {
                servers.insert(name.clone(), server_config_to_ui_json(cfg));
            }
            Ok((json!({ "mcpServers": Value::Object(servers) }), false))
        }

        _ => Ok((Value::Null, false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_json_converts_stdio_and_http_variants() {
        let stdio = ui_json_to_server_config(
            &json!({
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-memory"],
                "environment": { "FOO": "bar" }
            }),
            true,
            McpScope::User,
        )
        .expect("parse stdio");
        assert!(matches!(stdio.transport, McpTransport::Stdio { .. }));

        let sse = ui_json_to_server_config(
            &json!({
                "type": "streamableHttp",
                "url": "https://example.com/mcp",
                "http_headers": { "Authorization": "Bearer x" }
            }),
            false,
            McpScope::Project,
        )
        .expect("parse http");
        assert!(!sse.enabled);
        assert!(matches!(sse.transport, McpTransport::Http { .. }));
    }

    #[tokio::test]
    async fn workspace_mcp_save_and_load_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let save_arg = json!([{
            "action": "upsert",
            "source": "zcodeagentmcp",
            "name": "demo-http",
            "projectPath": dir.path().to_string_lossy(),
            "enabled": true,
            "config": {
                "type": "http",
                "url": "http://127.0.0.1:43210/mcp"
            }
        }]);
        let (res, changed) =
            handle_mcp_sync("saveMcpToUserDirectory", &save_arg, dir.path(), None)
                .await
                .expect("save workspace mcp");
        assert!(changed);
        assert_eq!(res["success"], json!(true));

        let load_arg = json!([{ "workspacePath": dir.path().to_string_lossy() }]);
        let (loaded, _) =
            handle_mcp_sync("loadMcpFromUserDirectory", &load_arg, dir.path(), None)
                .await
                .expect("load workspace mcp");
        let arr = loaded["servers"].as_array().expect("servers array");
        assert!(arr.iter().any(|s| s["name"] == "demo-http" && s["scope"] == "workspace"));
    }
}
