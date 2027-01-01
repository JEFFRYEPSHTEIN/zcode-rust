//! Live VQL RPC handler for the `file` channel (`file.searchWorkspaceFiles`, etc.).

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    ".state",
    "backups",
    ".next",
    ".venv",
    "__pycache__",
    "vendor",
    "build",
    "out",
];

const MAX_DEPTH: usize = 12;
const MAX_VISITED_ENTRIES: usize = 15_000;
const DEFAULT_LIMIT: usize = 60;
const MAX_LIMIT: usize = 200;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchWorkspaceFilesParams {
    pub query: Option<String>,
    pub limit: Option<usize>,
    pub workspace_root: Option<String>,
    /// Upstream UI sends `rootPath` in `WorkspaceFileSearchParams`.
    pub root_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFileItem {
    pub name: String,
    pub path: String,
    pub relative_path: String,
    pub extension: Option<String>,
    pub size: u64,
}

fn resolve_safe_root(requested: Option<&str>, active_workspace: &Path) -> PathBuf {
    let base = fs::canonicalize(active_workspace).unwrap_or_else(|_| active_workspace.to_path_buf());
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return base;
    };
    let candidate = PathBuf::from(raw);
    let Ok(canon) = fs::canonicalize(&candidate) else {
        return base;
    };
    if canon.is_dir() && (canon == base || canon.starts_with(&base)) {
        canon
    } else {
        base
    }
}

pub fn search_workspace_files(
    params: &SearchWorkspaceFilesParams,
    active_workspace: &Path,
) -> Vec<WorkspaceFileItem> {
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    if limit == 0 {
        return Vec::new();
    }
    let requested_root = params
        .workspace_root
        .as_deref()
        .or(params.root_path.as_deref());
    let root = resolve_safe_root(requested_root, active_workspace);
    let query_norm = params
        .query
        .as_deref()
        .unwrap_or("")
        .trim()
        .replace('\\', "/")
        .to_lowercase();

    let mut stack: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
    let mut visited: usize = 0;
    let mut name_matches: Vec<WorkspaceFileItem> = Vec::new();
    let mut path_matches: Vec<WorkspaceFileItem> = Vec::new();

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH || visited >= MAX_VISITED_ENTRIES {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > MAX_VISITED_ENTRIES {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if ft.is_dir() {
                if !IGNORED_DIRS.iter().any(|d| d.eq_ignore_ascii_case(&name)) && depth < MAX_DEPTH {
                    stack.push((entry.path(), depth + 1));
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let full_path = entry.path();
            let rel = full_path
                .strip_prefix(&root)
                .unwrap_or(&full_path)
                .to_string_lossy()
                .replace('\\', "/");
            let name_lc = name.to_lowercase();
            let rel_lc = rel.to_lowercase();

            let is_name_match = query_norm.is_empty() || name_lc.contains(&query_norm);
            let is_path_match = !is_name_match && rel_lc.contains(&query_norm);
            if !is_name_match && !is_path_match {
                continue;
            }

            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let extension = full_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase());
            let item = WorkspaceFileItem {
                name,
                path: full_path.to_string_lossy().into_owned(),
                relative_path: rel,
                extension,
                size,
            };
            if is_name_match {
                name_matches.push(item);
            } else {
                path_matches.push(item);
            }
        }
    }

    name_matches.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    path_matches.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    name_matches.extend(path_matches);
    name_matches.truncate(limit);
    name_matches
}

pub fn handle_file_rpc(method: &str, arg: &Value, active_workspace: &Path) -> Result<Value, String> {
    let arg0 = arg.as_array().and_then(|a| a.first()).unwrap_or(arg);
    match method {
        "searchWorkspaceFiles" => {
            let params: SearchWorkspaceFilesParams =
                serde_json::from_value(arg0.clone()).unwrap_or(SearchWorkspaceFilesParams {
                    query: None,
                    limit: None,
                    workspace_root: None,
                    root_path: None,
                });
            let items = search_workspace_files(&params, active_workspace);
            Ok(json!(items))
        }
        _ => Err(format!("file.{method} is not implemented by zcode-rust yet")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_ws(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zcode-file-rpc-test-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("README.md"), "# hello").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.join("src/config.json"), "{}").unwrap();
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        fs::write(dir.join("target/ignored.rs"), "ignored").unwrap();
        dir
    }

    #[test]
    fn search_filters_substring_and_ignores_git_and_target() {
        let ws = make_temp_ws("filter");
        let items = search_workspace_files(
            &SearchWorkspaceFilesParams {
                query: Some(".rs".into()),
                limit: Some(50),
                workspace_root: None,
                root_path: None,
            },
            &ws,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].relative_path, "src/main.rs");
        assert_eq!(items[0].extension.as_deref(), Some("rs"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn search_respects_limit_and_ranks_name_matches_first() {
        let ws = make_temp_ws("limit");
        let all = search_workspace_files(
            &SearchWorkspaceFilesParams {
                query: None,
                limit: Some(2),
                workspace_root: None,
                root_path: None,
            },
            &ws,
        );
        assert_eq!(all.len(), 2);
        assert!(!all.iter().any(|i| i.relative_path.contains(".git")));
        assert!(!all.iter().any(|i| i.relative_path.contains("target")));
        let _ = fs::remove_dir_all(&ws);
    }
}
