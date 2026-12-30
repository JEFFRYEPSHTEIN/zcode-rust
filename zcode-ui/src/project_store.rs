use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zcode_core::Store;

const LOCAL_HOST_ID: &str = "local";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    #[serde(rename = "isSymbolicLink", skip_serializing_if = "Option::is_none")]
    pub is_symbolic_link: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectRoot {
    #[serde(rename = "rootPath")]
    pub root_path: String,
    pub position: usize,
    #[serde(rename = "isPrimary")]
    pub is_primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VirtualProject {
    #[serde(rename = "primaryRootStatus", skip_serializing_if = "Option::is_none")]
    pub primary_root_status: Option<String>,
    pub id: String,
    #[serde(rename = "hostId")]
    pub host_id: String,
    pub name: String,
    #[serde(rename = "nameOverridden")]
    pub name_overridden: bool,
    pub roots: Vec<ProjectRoot>,
    pub position: usize,
    pub pinned: bool,
    pub deleted: bool,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectTaskNode {
    #[serde(rename = "taskId")]
    pub task_id: String,
    pub title: String,
    #[serde(rename = "workspacePath")]
    pub workspace_path: String,
    #[serde(rename = "projectId")]
    pub project_id: Option<String>,
    #[serde(rename = "hostId")]
    pub host_id: String,
    pub pinned: bool,
    pub archived: bool,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectTree {
    pub projects: Vec<VirtualProject>,
    pub tasks: Vec<ProjectTaskNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SaveProjectInput {
    #[serde(rename = "reuseExistingRoot")]
    pub reuse_existing_root: Option<bool>,
    pub id: Option<String>,
    #[serde(rename = "hostId")]
    pub host_id: Option<String>,
    pub name: Option<String>,
    #[serde(rename = "defaultName")]
    pub default_name: Option<String>,
    pub roots: Option<Vec<String>>,
    #[serde(rename = "primaryRoot")]
    pub primary_root: Option<String>,
    pub pinned: Option<bool>,
    #[serde(rename = "restoreProjectId")]
    pub restore_project_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PersistedProjects {
    next_seq: u64,
    projects: Vec<VirtualProject>,
    task_projects: HashMap<String, Option<String>>,
    task_timestamps: HashMap<String, (u64, u64)>,
    task_session_ids: HashMap<String, String>,
}

pub struct ProjectStore {
    file_path: PathBuf,
    default_workspace: PathBuf,
    inner: Mutex<PersistedProjects>,
}

impl ProjectStore {
    pub fn open(state_dir: &Path, default_workspace: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(state_dir)?;
        let file_path = state_dir.join("virtual_projects.json");
        let mut state = if file_path.is_file() {
            let raw = fs::read_to_string(&file_path)?;
            serde_json::from_str::<PersistedProjects>(&raw).unwrap_or_default()
        } else {
            PersistedProjects::default()
        };

        let mut dirty = false;
        if state.projects.is_empty() {
            let now = now_millis();
            let ws_str = path_to_string(&default_workspace);
            let name = folder_display_name(&default_workspace);
            state.next_seq = 1;
            state.projects.push(VirtualProject {
                primary_root_status: Some(root_status(&ws_str)),
                id: "proj-1".to_string(),
                host_id: LOCAL_HOST_ID.to_string(),
                name,
                name_overridden: false,
                roots: vec![ProjectRoot {
                    root_path: ws_str,
                    position: 0,
                    is_primary: true,
                }],
                position: 0,
                pinned: false,
                deleted: false,
                created_at: now,
                updated_at: now,
            });
            dirty = true;
        } else if state.next_seq == 0 {
            state.next_seq = state.projects.len() as u64 + 1;
            dirty = true;
        }

        if dirty || !file_path.is_file() {
            persist_state(&file_path, &state)?;
        }

        Ok(Self {
            file_path,
            default_workspace,
            inner: Mutex::new(state),
        })
    }

    pub fn default_workspace_str(&self) -> String {
        path_to_string(&self.default_workspace)
    }

    /// Associates a numeric `zcode_core::Store` task ID with the external V4 `sessionId`
    /// (such as a prewarmed draft ID or client-supplied UUID) so `project.readTree` and
    /// `zcode-agent` always agree on the same `taskId` / `sessionId`.
    pub fn bind_session_id(&self, core_task_id: u64, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let core_key = core_task_id.to_string();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = if sid == core_key {
            guard.task_session_ids.remove(&core_key).is_some()
        } else {
            guard
                .task_session_ids
                .insert(core_key, sid.to_string())
                .as_deref()
                != Some(sid)
        };
        if changed {
            let _ = persist_state(&self.file_path, &guard);
        }
    }

    pub fn session_id_for_task(&self, core_task_id: u64) -> String {
        let core_key = core_task_id.to_string();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .task_session_ids
            .get(&core_key)
            .cloned()
            .unwrap_or(core_key)
    }

    pub fn core_task_id_for_session(&self, session_id: &str) -> Option<u64> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((core_key, _)) = guard
            .task_session_ids
            .iter()
            .find(|(_, sid)| sid.as_str() == session_id)
            && let Ok(parsed) = core_key.parse::<u64>()
        {
            return Some(parsed);
        }
        session_id.parse::<u64>().ok()
    }

    pub fn read_directory(
        &self,
        target_path: Option<&str>,
        include_hidden: bool,
    ) -> Result<Value, String> {
        let dir = match target_path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => PathBuf::from(raw),
            None => self.default_workspace.clone(),
        };
        let rd = fs::read_dir(&dir)
            .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;

        let mut entries = Vec::new();
        for item in rd {
            let Ok(entry) = item else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let entry_path = entry.path();
            let symlink_meta = fs::symlink_metadata(&entry_path).ok();
            let is_symlink = symlink_meta
                .as_ref()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);

            let is_dir = fs::metadata(&entry_path)
                .map(|m| m.is_dir())
                .unwrap_or(false);

            entries.push(FileEntry {
                name,
                path: path_to_string(&entry_path),
                entry_type: if is_dir {
                    "directory".to_string()
                } else {
                    "file".to_string()
                },
                is_symbolic_link: if is_symlink { Some(true) } else { None },
            });
        }

        entries.sort_by(|a, b| {
            let a_dir = a.entry_type == "directory";
            let b_dir = b.entry_type == "directory";
            b_dir
                .cmp(&a_dir)
                .then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
                .then_with(|| a.name.cmp(&b.name))
        });

        Ok(json!({
            "path": path_to_string(&dir),
            "entries": entries,
        }))
    }

    pub fn read_projects(&self, include_deleted: bool, host_id: Option<&str>) -> Vec<VirtualProject> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        collect_projects(&guard.projects, include_deleted, host_id)
    }

    pub fn read_tree(
        &self,
        core_store: &Arc<Mutex<Store>>,
        include_deleted: bool,
        include_deleted_tasks: bool,
        host_id: Option<&str>,
    ) -> ProjectTree {
        let workspace_snap = {
            let store_guard = core_store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store_guard.snapshot()
        };

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let projects = collect_projects(&guard.projects, include_deleted, host_id);
        let default_ws = self.default_workspace_str();
        let now = now_millis();
        let mut dirty_timestamps = false;

        // Build running task index from workspace.runs if needed.
        let mut tasks_out = Vec::with_capacity(workspace_snap.tasks.len());
        for task in &workspace_snap.tasks {
            if task.archived && !include_deleted_tasks {
                continue;
            }
            let core_tid = task.id.to_string();
            let tid = guard
                .task_session_ids
                .get(&core_tid)
                .cloned()
                .unwrap_or_else(|| core_tid.clone());
            let (created_at, updated_at) = match guard
                .task_timestamps
                .get(&tid)
                .or_else(|| guard.task_timestamps.get(&core_tid))
                .copied()
            {
                Some(pair) => pair,
                None => {
                    let ts = now.saturating_add(task.id);
                    guard.task_timestamps.insert(tid.clone(), (ts, ts));
                    dirty_timestamps = true;
                    (ts, ts)
                }
            };

            let resolved_project_id = resolve_task_project_id(
                &tid,
                &task.project,
                &guard.projects,
                &guard.task_projects,
            );

            let ws_path = resolved_project_id
                .as_deref()
                .and_then(|pid| guard.projects.iter().find(|p| p.id == pid))
                .and_then(primary_root_of)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if Path::new(&task.project).is_absolute() {
                        task.project.clone()
                    } else {
                        default_ws.clone()
                    }
                });

            tasks_out.push(ProjectTaskNode {
                task_id: tid,
                title: task.title.clone(),
                workspace_path: ws_path,
                project_id: resolved_project_id,
                host_id: LOCAL_HOST_ID.to_string(),
                pinned: task.pinned,
                archived: task.archived,
                created_at,
                updated_at,
                status: Some("idle".to_string()),
            });
        }

        if dirty_timestamps {
            let _ = persist_state(&self.file_path, &guard);
        }

        ProjectTree {
            projects,
            tasks: tasks_out,
        }
    }

    pub fn list_sessions_view(&self, core_store: &Arc<Mutex<Store>>) -> Value {
        let tree = self.read_tree(core_store, false, true, None);
        let items: Vec<Value> = tree
            .tasks
            .into_iter()
            .map(|t| {
                json!({
                    "id": t.task_id,
                    "taskId": t.task_id,
                    "sessionId": t.task_id,
                    "title": t.title,
                    "workspacePath": t.workspace_path,
                    "projectId": t.project_id,
                    "hostId": t.host_id,
                    "pinned": t.pinned,
                    "archived": t.archived,
                    "createdAt": t.created_at,
                    "updatedAt": t.updated_at,
                    "status": t.status.unwrap_or_else(|| "idle".to_string()),
                })
            })
            .collect();
        Value::Array(items)
    }

    pub fn save_project(&self, input: SaveProjectInput) -> Result<VirtualProject, String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = now_millis();

        if let Some(restore_id) = input.restore_project_id.as_deref()
            && let Some(idx) = guard.projects.iter().position(|p| p.id == restore_id)
        {
            guard.projects[idx].deleted = false;
            guard.projects[idx].updated_at = now;
            if let Some(pinned) = input.pinned {
                guard.projects[idx].pinned = pinned;
            }
            if let Some(name) = input.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                guard.projects[idx].name = name.to_string();
                guard.projects[idx].name_overridden = true;
            }
            let mut out = guard.projects[idx].clone();
            refresh_status(&mut out);
            persist_state(&self.file_path, &guard)
                .map_err(|e| format!("failed to persist virtual_projects.json: {e}"))?;
            return Ok(out);
        }

        let normalized_roots = build_roots(
            input.roots.as_deref(),
            input.primary_root.as_deref(),
            &self.default_workspace,
        )?;

        if input.id.is_none()
            && input.reuse_existing_root.unwrap_or(false)
            && let Some(primary) = normalized_roots.iter().find(|r| r.is_primary)
            && let Some(idx) = guard.projects.iter().position(|p| {
                primary_root_of(p) == Some(primary.root_path.as_str())
            })
        {
            guard.projects[idx].deleted = false;
            guard.projects[idx].updated_at = now;
            if let Some(pinned) = input.pinned {
                guard.projects[idx].pinned = pinned;
            }
            let mut out = guard.projects[idx].clone();
            refresh_status(&mut out);
            persist_state(&self.file_path, &guard)
                .map_err(|e| format!("failed to persist virtual_projects.json: {e}"))?;
            return Ok(out);
        }

        if let Some(target_id) = input.id.as_deref()
            && let Some(idx) = guard.projects.iter().position(|p| p.id == target_id)
        {
            if input.roots.is_some() || input.primary_root.is_some() {
                guard.projects[idx].roots = normalized_roots;
            }
            if let Some(host) = input.host_id.as_deref().filter(|s| !s.is_empty()) {
                guard.projects[idx].host_id = host.to_string();
            }
            if let Some(pinned) = input.pinned {
                guard.projects[idx].pinned = pinned;
            }
            if let Some(raw_name) = input.name.as_deref() {
                let trimmed = raw_name.trim();
                if trimmed.is_empty() {
                    let fallback = guard.projects[idx]
                        .roots
                        .iter()
                        .find(|r| r.is_primary)
                        .map(|r| folder_display_name(Path::new(&r.root_path)))
                        .unwrap_or_else(|| "Project".to_string());
                    guard.projects[idx].name = fallback;
                    guard.projects[idx].name_overridden = false;
                } else {
                    guard.projects[idx].name = trimmed.to_string();
                    guard.projects[idx].name_overridden = true;
                }
            }
            guard.projects[idx].deleted = false;
            guard.projects[idx].updated_at = now;
            let mut out = guard.projects[idx].clone();
            refresh_status(&mut out);
            persist_state(&self.file_path, &guard)
                .map_err(|e| format!("failed to persist virtual_projects.json: {e}"))?;
            return Ok(out);
        }

        // Create a brand new VirtualProject.
        let primary_path = normalized_roots
            .iter()
            .find(|r| r.is_primary)
            .map(|r| r.root_path.clone())
            .unwrap_or_else(|| self.default_workspace_str());

        let explicit_name = input
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let name_overridden = explicit_name.is_some();
        let computed_name = explicit_name
            .map(str::to_string)
            .or_else(|| {
                input
                    .default_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| folder_display_name(Path::new(&primary_path)));

        guard.next_seq = guard.next_seq.saturating_add(1);
        let id = input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("proj-{}", guard.next_seq));
        let position = guard.projects.len();

        let mut project = VirtualProject {
            primary_root_status: Some(root_status(&primary_path)),
            id,
            host_id: input
                .host_id
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| LOCAL_HOST_ID.to_string()),
            name: computed_name,
            name_overridden,
            roots: normalized_roots,
            position,
            pinned: input.pinned.unwrap_or(false),
            deleted: false,
            created_at: now,
            updated_at: now,
        };
        refresh_status(&mut project);
        guard.projects.push(project.clone());
        reindex_positions(&mut guard.projects);
        persist_state(&self.file_path, &guard)
            .map_err(|e| format!("failed to persist virtual_projects.json: {e}"))?;
        Ok(project)
    }

    pub fn set_deleted(&self, project_id: &str, deleted: bool) -> Result<bool, String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(proj) = guard.projects.iter_mut().find(|p| p.id == project_id) else {
            return Ok(false);
        };
        proj.deleted = deleted;
        proj.updated_at = now_millis();
        persist_state(&self.file_path, &guard)
            .map_err(|e| format!("failed to persist virtual_projects.json: {e}"))?;
        Ok(true)
    }

    pub fn reorder_projects(&self, ordered_ids: &[String]) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let order_map: HashMap<&str, usize> = ordered_ids
            .iter()
            .enumerate()
            .map(|(idx, id)| (id.as_str(), idx))
            .collect();
        let fallback_base = ordered_ids.len();
        guard.projects.sort_by_key(|p| {
            order_map
                .get(p.id.as_str())
                .copied()
                .unwrap_or(fallback_base + p.position)
        });
        reindex_positions(&mut guard.projects);
        persist_state(&self.file_path, &guard)
            .map_err(|e| format!("failed to persist virtual_projects.json: {e}"))?;
        Ok(())
    }

    pub fn move_task(&self, task_id: &str, project_id: Option<String>) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pid) = project_id.as_deref()
            && !guard.projects.iter().any(|p| p.id == pid)
        {
            return Err(format!("unknown projectId: {pid}"));
        }
        guard.task_projects.insert(task_id.to_string(), project_id);
        let now = now_millis();
        let entry = guard
            .task_timestamps
            .entry(task_id.to_string())
            .or_insert((now, now));
        entry.1 = now;
        persist_state(&self.file_path, &guard)
            .map_err(|e| format!("failed to persist virtual_projects.json: {e}"))?;
        Ok(())
    }

    pub fn prepare_session(&self, project_id: Option<&str>) -> Value {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let chosen = project_id
            .and_then(|pid| guard.projects.iter().find(|p| p.id == pid && !p.deleted))
            .or_else(|| guard.projects.iter().find(|p| !p.deleted));

        match chosen {
            Some(proj) => {
                let (ws, extra) = split_roots(proj, &self.default_workspace_str());
                json!({
                    "workspacePath": ws,
                    "additionalDirectories": extra,
                    "projectId": proj.id,
                })
            }
            None => json!({
                "workspacePath": self.default_workspace_str(),
                "additionalDirectories": [],
                "projectId": Value::Null,
            }),
        }
    }

    pub fn resolve_session_directories(
        &self,
        task_id: Option<&str>,
        workspace_path: Option<&str>,
    ) -> Value {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let matched = task_id
            .and_then(|tid| guard.task_projects.get(tid))
            .and_then(Option::as_deref)
            .and_then(|pid| guard.projects.iter().find(|p| p.id == pid))
            .or_else(|| {
                workspace_path.and_then(|wp| {
                    guard
                        .projects
                        .iter()
                        .find(|p| primary_root_of(p) == Some(wp))
                })
            });

        match matched {
            Some(proj) => {
                let (ws, extra) = split_roots(proj, &self.default_workspace_str());
                json!({
                    "workspacePath": workspace_path.unwrap_or(&ws),
                    "additionalDirectories": extra,
                    "projectId": proj.id,
                })
            }
            None => {
                let ws = workspace_path
                    .map(str::to_string)
                    .unwrap_or_else(|| self.default_workspace_str());
                json!({
                    "workspacePath": ws,
                    "additionalDirectories": [],
                    "projectId": Value::Null,
                })
            }
        }
    }

    /// Dispatches RPC methods on the `project` channel.
    /// Returns `(response_payload, did_change_projects_or_tree)`.
    pub fn dispatch(
        &self,
        method: &str,
        args: &Value,
        core_store: &Arc<Mutex<Store>>,
    ) -> Result<(Value, bool), String> {
        let arg0 = first_arg(args);
        match method {
            "readDirectory" => {
                let path = arg0
                    .as_str()
                    .or_else(|| arg0.get("path").and_then(Value::as_str));
                let include_hidden = arg0
                    .get("includeHidden")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok((self.read_directory(path, include_hidden)?, false))
            }
            "readProjects" | "list" | "getAll" => {
                let include_deleted = arg0
                    .get("includeDeleted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let host_id = arg0.get("hostId").and_then(Value::as_str);
                let list = self.read_projects(include_deleted, host_id);
                let val = serde_json::to_value(list).map_err(|e| e.to_string())?;
                Ok((val, false))
            }
            "readTree" => {
                let include_deleted = arg0
                    .get("includeDeleted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let include_deleted_tasks = arg0
                    .get("includeDeletedTasks")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let host_id = arg0.get("hostId").and_then(Value::as_str);
                let tree = self.read_tree(
                    core_store,
                    include_deleted,
                    include_deleted_tasks,
                    host_id,
                );
                let val = serde_json::to_value(tree).map_err(|e| e.to_string())?;
                Ok((val, false))
            }
            "saveProject" => {
                let input: SaveProjectInput =
                    serde_json::from_value(arg0.clone()).map_err(|e| format!("invalid SaveProjectInput: {e}"))?;
                let saved = self.save_project(input)?;
                let val = serde_json::to_value(saved).map_err(|e| e.to_string())?;
                Ok((val, true))
            }
            "deleteProject" => {
                let id = extract_id(arg0, "id")
                    .ok_or_else(|| "deleteProject requires project id".to_string())?;
                let changed = self.set_deleted(id, true)?;
                Ok((Value::Null, changed))
            }
            "restoreProject" => {
                let id = extract_id(arg0, "id")
                    .ok_or_else(|| "restoreProject requires project id".to_string())?;
                let changed = self.set_deleted(id, false)?;
                Ok((Value::Null, changed))
            }
            "reorderProjects" => {
                let ids_val = if arg0.is_array() {
                    arg0
                } else {
                    arg0.get("ids")
                        .or_else(|| arg0.get("projectIds"))
                        .unwrap_or(&Value::Null)
                };
                let ids: Vec<String> = ids_val
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                self.reorder_projects(&ids)?;
                Ok((Value::Null, true))
            }
            "moveTask" => {
                let task_id = arg0
                    .get("task")
                    .and_then(|t| t.get("taskId").or_else(|| t.get("id")))
                    .and_then(Value::as_str)
                    .or_else(|| arg0.get("taskId").and_then(Value::as_str))
                    .ok_or_else(|| "moveTask requires task.taskId".to_string())?;
                let project_id = arg0
                    .get("projectId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                self.move_task(task_id, project_id)?;
                Ok((Value::Null, true))
            }
            "prepareSession" => {
                let project_id = arg0.get("projectId").and_then(Value::as_str);
                Ok((self.prepare_session(project_id), false))
            }
            "resolveSessionDirectories" => {
                let task_obj = arg0.get("task").unwrap_or(arg0);
                let task_id = task_obj
                    .get("taskId")
                    .or_else(|| task_obj.get("id"))
                    .and_then(Value::as_str);
                let workspace_path = task_obj.get("workspacePath").and_then(Value::as_str);
                Ok((self.resolve_session_directories(task_id, workspace_path), false))
            }
            _ => Ok((Value::Null, false)),
        }
    }
}

fn collect_projects(
    projects: &[VirtualProject],
    include_deleted: bool,
    host_id: Option<&str>,
) -> Vec<VirtualProject> {
    let mut list: Vec<VirtualProject> = projects
        .iter()
        .filter(|p| include_deleted || !p.deleted)
        .filter(|p| match host_id.filter(|h| !h.is_empty()) {
            Some(h) => p.host_id == h,
            None => true,
        })
        .cloned()
        .map(|mut p| {
            refresh_status(&mut p);
            p
        })
        .collect();
    list.sort_by_key(|p| p.position);
    list
}

fn resolve_task_project_id(
    task_id: &str,
    task_project: &str,
    projects: &[VirtualProject],
    explicit_map: &HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(mapped) = explicit_map.get(task_id) {
        return mapped.clone();
    }
    let active: Vec<&VirtualProject> = projects.iter().filter(|p| !p.deleted).collect();
    if !task_project.trim().is_empty() {
        if let Some(found) = active.iter().find(|p| {
            p.id == task_project
                || p.name.eq_ignore_ascii_case(task_project)
                || p.roots.iter().any(|r| {
                    r.root_path == task_project
                        || folder_display_name(Path::new(&r.root_path))
                            .eq_ignore_ascii_case(task_project)
                })
        }) {
            return Some(found.id.clone());
        }
    }
    active.first().map(|p| p.id.clone())
}

fn build_roots(
    roots_input: Option<&[String]>,
    primary_input: Option<&str>,
    fallback_workspace: &Path,
) -> Result<Vec<ProjectRoot>, String> {
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(primary) = primary_input.map(str::trim).filter(|s| !s.is_empty()) {
        ordered.push(primary.to_string());
        seen.insert(primary.to_string());
    }
    if let Some(list) = roots_input {
        for r in list {
            let trimmed = r.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                ordered.push(trimmed.to_string());
            }
        }
    }
    if ordered.is_empty() {
        ordered.push(path_to_string(fallback_workspace));
    }

    let chosen_primary = primary_input
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| ordered[0].clone());

    if !Path::new(&chosen_primary).is_dir() {
        return Err(format!("project directory does not exist: {chosen_primary}"));
    }

    Ok(ordered
        .into_iter()
        .enumerate()
        .map(|(idx, root_path)| {
            let is_primary = root_path == chosen_primary;
            ProjectRoot {
                root_path,
                position: idx,
                is_primary,
            }
        })
        .collect())
}

fn split_roots(project: &VirtualProject, fallback_ws: &str) -> (String, Vec<String>) {
    let primary = primary_root_of(project)
        .unwrap_or(fallback_ws)
        .to_string();
    let extras = project
        .roots
        .iter()
        .filter(|r| !r.is_primary && r.root_path != primary)
        .map(|r| r.root_path.clone())
        .collect();
    (primary, extras)
}

fn primary_root_of(project: &VirtualProject) -> Option<&str> {
    project
        .roots
        .iter()
        .find(|r| r.is_primary)
        .or_else(|| project.roots.first())
        .map(|r| r.root_path.as_str())
}

fn refresh_status(project: &mut VirtualProject) {
    if let Some(root) = primary_root_of(project) {
        project.primary_root_status = Some(root_status(root));
    }
}

fn root_status(path_str: &str) -> String {
    if Path::new(path_str).is_dir() {
        "available".to_string()
    } else {
        "missing".to_string()
    }
}

fn reindex_positions(projects: &mut [VirtualProject]) {
    for (idx, proj) in projects.iter_mut().enumerate() {
        proj.position = idx;
    }
}

fn folder_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("workspace")
        .to_string()
}

fn extract_id<'a>(arg0: &'a Value, field: &str) -> Option<&'a str> {
    arg0.as_str()
        .or_else(|| arg0.get(field).and_then(Value::as_str))
        .or_else(|| arg0.get("projectId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

fn first_arg(args: &Value) -> &Value {
    match args.as_array() {
        Some(arr) => arr.first().unwrap_or(&Value::Null),
        None => args,
    }
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn persist_state(path: &Path, state: &PersistedProjects) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = path.with_file_name(format!(
        ".virtual_projects.json.{}.{nanos}.tmp",
        std::process::id()
    ));
    fs::write(&tmp_path, bytes)?;
    fs::rename(&tmp_path, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_directory_sorts_dirs_first_and_filters_hidden() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
        fs::write(ws.join("Cargo.toml"), "[package]").expect("write Cargo.toml");
        fs::write(ws.join(".env"), "SECRET=1").expect("write .env");
        fs::write(ws.join("alpha.txt"), "hello").expect("write alpha");

        let pstore = ProjectStore::open(&tmp.path().join("state"), ws.clone()).expect("open");
        let (res, _) = pstore
            .dispatch(
                "readDirectory",
                &json!([{ "path": ws.to_string_lossy() }]),
                &Arc::new(Mutex::new(Store::open(&tmp.path().join("core")).expect("store"))),
            )
            .expect("readDirectory");

        let names: Vec<&str> = res["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert_eq!(names, vec!["src", "alpha.txt", "Cargo.toml"]);

        let (with_hidden, _) = pstore
            .dispatch(
                "readDirectory",
                &json!([{ "path": ws.to_string_lossy(), "includeHidden": true }]),
                &Arc::new(Mutex::new(Store::open(&tmp.path().join("core")).expect("store"))),
            )
            .expect("readDirectory hidden");
        let hidden_names: Vec<&str> = with_hidden["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert_eq!(
            hidden_names,
            vec![".git", "src", ".env", "alpha.txt", "Cargo.toml"]
        );
    }

    #[test]
    fn lifecycle_save_delete_restore_reorder_and_tree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws1 = tmp.path().join("project_one");
        let ws2 = tmp.path().join("project_two");
        fs::create_dir_all(&ws1).expect("ws1");
        fs::create_dir_all(&ws2).expect("ws2");

        let core = Arc::new(Mutex::new(
            Store::open(&tmp.path().join("core_state")).expect("core store"),
        ));
        let pstore = ProjectStore::open(&tmp.path().join("state"), ws1.clone()).expect("open");

        let (created_val, changed) = pstore
            .dispatch(
                "saveProject",
                &json!([{
                    "name": "Second App",
                    "roots": [ws2.to_string_lossy()],
                    "pinned": true
                }]),
                &core,
            )
            .expect("saveProject");
        assert!(changed);
        let second_id = created_val["id"].as_str().expect("id").to_string();
        assert_eq!(created_val["name"], "Second App");
        assert_eq!(created_val["pinned"], true);

        // Reorder so Second App comes first
        pstore
            .dispatch(
                "reorderProjects",
                &json!([[second_id.clone(), "proj-1"]]),
                &core,
            )
            .expect("reorder");
        let listed = pstore.read_projects(false, None);
        assert_eq!(listed[0].id, second_id);
        assert_eq!(listed[1].id, "proj-1");

        // Soft delete and restore
        pstore
            .dispatch("deleteProject", &json!([second_id.clone()]), &core)
            .expect("delete");
        assert_eq!(pstore.read_projects(false, None).len(), 1);
        assert_eq!(pstore.read_projects(true, None).len(), 2);

        pstore
            .dispatch("restoreProject", &json!([second_id.clone()]), &core)
            .expect("restore");
        assert_eq!(pstore.read_projects(false, None).len(), 2);

        let (tree, _) = pstore
            .dispatch("readTree", &json!([{}]), &core)
            .expect("readTree");
        assert_eq!(tree["projects"].as_array().expect("projects").len(), 2);
    }
}
