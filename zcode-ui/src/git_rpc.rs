//! Live `git` channel RPC implementation (`IGitService` from `packages/shared/src/git.ts`).
//!
//! All `git` invocations run asynchronously via `tokio::process::Command` with a
//! bounded timeout, `GIT_TERMINAL_PROMPT=0`, and `CREATE_NO_WINDOW` (`0x0800_0000`)
//! on Windows so background polling never flashes console windows.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::process::Command;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DIFF_BYTES: usize = 512 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct GitOut {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<GitOut, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("git {} timed out", args.first().copied().unwrap_or("")))?
        .map_err(|e| format!("failed to spawn git: {e}"))?;

    Ok(GitOut {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

async fn git_available(cwd: &Path) -> bool {
    matches!(run_git(cwd, &["--version"]).await, Ok(o) if o.code == 0)
}

fn resolve_workspace(arg0: &Value, default_workspace: &Path) -> PathBuf {
    if let Some(ws) = arg0
        .get("workspacePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(ws);
        if p.is_dir() {
            return p;
        }
    }
    default_workspace.to_path_buf()
}

fn normalize_slashes(s: &str) -> String {
    s.replace('\\', "/")
}

fn non_repo_summary(ws: &Path, is_git_available: bool) -> Value {
    let ws_str = ws.to_string_lossy().into_owned();
    json!({
        "workspacePath": ws_str,
        "repoRoot": "",
        "workspaceInRepoPath": "",
        "autoRefreshWatchPaths": [],
        "branchName": null,
        "trackingBranchName": null,
        "headRefType": "detached",
        "ahead": 0,
        "behind": 0,
        "isDirty": false,
        "isGitAvailable": is_git_available,
        "isRepository": false,
    })
}

async fn repo_summary(ws: &Path) -> Value {
    if !ws.is_dir() {
        return non_repo_summary(ws, false);
    }
    let top = match run_git(ws, &["rev-parse", "--show-toplevel"]).await {
        Ok(o) if o.code == 0 => o.stdout.trim().to_string(),
        Ok(_) => return non_repo_summary(ws, true),
        Err(_) => return non_repo_summary(ws, git_available(ws).await),
    };
    let repo_root = PathBuf::from(&top);
    let prefix = run_git(ws, &["rev-parse", "--show-prefix"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout.trim().trim_end_matches('/').to_string())
        .unwrap_or_default();

    let (branch_name, head_ref_type) = match run_git(ws, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await {
        Ok(o) if o.code == 0 && !o.stdout.trim().is_empty() => (Some(o.stdout.trim().to_string()), "branch"),
        _ => (None, "detached"),
    };

    let tracking = match run_git(ws, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"]).await {
        Ok(o) if o.code == 0 && !o.stdout.trim().is_empty() => Some(o.stdout.trim().to_string()),
        _ => None,
    };

    let (ahead, behind) = if tracking.is_some() {
        match run_git(ws, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]).await {
            Ok(o) if o.code == 0 => {
                let mut parts = o.stdout.split_whitespace();
                let a = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let b = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                (a, b)
            }
            _ => (0, 0),
        }
    } else {
        (0, 0)
    };

    let is_dirty = match run_git(ws, &["status", "--porcelain=v1", "-uall"]).await {
        Ok(o) if o.code == 0 => !o.stdout.trim().is_empty(),
        _ => false,
    };

    let git_dir = run_git(ws, &["rev-parse", "--git-dir"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| {
            let p = PathBuf::from(o.stdout.trim());
            if p.is_absolute() { p } else { ws.join(p) }
        });

    let mut watch_paths = Vec::new();
    if let Some(gd) = git_dir {
        watch_paths.push(json!({
            "path": gd.to_string_lossy(),
            "recursive": false,
        }));
    }

    json!({
        "workspacePath": ws.to_string_lossy(),
        "repoRoot": repo_root.to_string_lossy(),
        "workspaceInRepoPath": prefix,
        "autoRefreshWatchPaths": watch_paths,
        "branchName": branch_name,
        "trackingBranchName": tracking,
        "headRefType": head_ref_type,
        "ahead": ahead,
        "behind": behind,
        "isDirty": is_dirty,
        "isGitAvailable": true,
        "isRepository": true,
    })
}

async fn workspace_repo_info(ws: &Path) -> Value {
    let available = ws.is_dir() && git_available(ws).await;
    if !available {
        return json!({
            "workspacePath": ws.to_string_lossy(),
            "kind": "not-repository",
            "isGitAvailable": false,
        });
    }
    let git_dir = run_git(ws, &["rev-parse", "--git-dir"]).await;
    let common_dir = run_git(ws, &["rev-parse", "--git-common-dir"]).await;
    let kind = match (git_dir, common_dir) {
        (Ok(gd), Ok(cd)) if gd.code == 0 && cd.code == 0 => {
            let g = normalize_slashes(gd.stdout.trim());
            let c = normalize_slashes(cd.stdout.trim());
            if g != c && g.contains("/worktrees/") {
                "linked-worktree"
            } else {
                "main-tree"
            }
        }
        _ => "not-repository",
    };
    json!({
        "workspacePath": ws.to_string_lossy(),
        "kind": kind,
        "isGitAvailable": true,
    })
}

async fn local_branches(ws: &Path) -> Value {
    let (current, head_ref_type) = match run_git(ws, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await {
        Ok(o) if o.code == 0 && !o.stdout.trim().is_empty() => (Some(o.stdout.trim().to_string()), "branch"),
        _ => (None, "detached"),
    };
    let mut branches = Vec::new();
    if let Ok(out) = run_git(
        ws,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)\t%(HEAD)\t%(upstream:short)\t%(objectname:short)\t%(committerdate:unix)",
            "refs/heads",
        ],
    )
    .await
        && out.code == 0
    {
        for line in out.stdout.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            let name = parts.first().copied().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let is_current = parts.get(1).copied().unwrap_or("").trim() == "*";
            let upstream = parts
                .get(2)
                .copied()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let hash = parts
                .get(3)
                .copied()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let ts_ms = parts
                .get(4)
                .and_then(|s| s.trim().parse::<i64>().ok())
                .map(|secs| secs * 1000);
            branches.push(json!({
                "name": name,
                "isCurrent": is_current,
                "upstreamName": upstream,
                "commitHash": hash,
                "commitTimestampMs": ts_ms,
            }));
        }
    }
    json!({
        "headRefType": head_ref_type,
        "currentBranchName": current,
        "branches": branches,
    })
}

fn parse_numstat(raw: &str) -> HashMap<String, (u64, u64)> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let added = parts[0].trim().parse::<u64>().unwrap_or(0);
        let removed = parts[1].trim().parse::<u64>().unwrap_or(0);
        let path = parts[2].trim().to_string();
        map.insert(path, (added, removed));
    }
    map
}

fn status_kind(code: char) -> &'static str {
    match code {
        'A' | '?' => "added",
        'D' => "deleted",
        'R' | 'C' => "renamed",
        _ => "modified",
    }
}

pub(crate) fn parse_porcelain_changes(
    porcelain: &str,
    unstaged_stats: &HashMap<String, (u64, u64)>,
    staged_stats: &HashMap<String, (u64, u64)>,
    prefix: &str,
    source_filter: Option<&str>,
) -> Vec<Value> {
    let mut out = Vec::new();
    for line in porcelain.lines() {
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let raw_path = line[3..].trim();
        let repo_rel = raw_path
            .rsplit_once(" -> ")
            .map(|(_, dst)| dst)
            .unwrap_or(raw_path)
            .trim_matches('"')
            .to_string();
        let ws_rel = if !prefix.is_empty() {
            repo_rel
                .strip_prefix(&format!("{prefix}/"))
                .unwrap_or(&repo_rel)
                .to_string()
        } else {
            repo_rel.clone()
        };

        let is_untracked = x == '?' && y == '?';
        let is_conflicted = matches!(
            (x, y),
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')
        );

        let emit_staged = !is_untracked && x != ' ' && x != '?';
        let emit_unstaged = is_untracked || (y != ' ' && y != '?');

        if emit_staged && source_filter != Some("unstaged") {
            let (added, removed) = staged_stats.get(&repo_rel).copied().unwrap_or((0, 0));
            out.push(json!({
                "path": ws_rel,
                "repoRelativePath": repo_rel,
                "workspaceRelativePath": ws_rel,
                "x": x.to_string(),
                "y": y.to_string(),
                "kind": status_kind(x),
                "section": if is_conflicted { "conflicted" } else { "staged" },
                "added": added,
                "removed": removed,
                "isStaged": true,
                "isUntracked": false,
                "isConflicted": is_conflicted,
            }));
        }
        if emit_unstaged && source_filter != Some("staged") {
            let (added, removed) = unstaged_stats.get(&repo_rel).copied().unwrap_or((0, 0));
            let section = if is_conflicted {
                "conflicted"
            } else if is_untracked {
                "untracked"
            } else {
                "unstaged"
            };
            out.push(json!({
                "path": ws_rel,
                "repoRelativePath": repo_rel,
                "workspaceRelativePath": ws_rel,
                "x": x.to_string(),
                "y": y.to_string(),
                "kind": status_kind(if is_untracked { '?' } else { y }),
                "section": section,
                "added": added,
                "removed": removed,
                "isStaged": false,
                "isUntracked": is_untracked,
                "isConflicted": is_conflicted,
            }));
        }
    }
    out
}

async fn get_changes(ws: &Path, source_filter: Option<&str>) -> Vec<Value> {
    let Ok(status) = run_git(ws, &["status", "--porcelain=v1", "-uall"]).await else {
        return Vec::new();
    };
    if status.code != 0 {
        return Vec::new();
    }
    let prefix = run_git(ws, &["rev-parse", "--show-prefix"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout.trim().trim_end_matches('/').to_string())
        .unwrap_or_default();
    let unstaged_stats = run_git(ws, &["diff", "--numstat"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| parse_numstat(&o.stdout))
        .unwrap_or_default();
    let staged_stats = run_git(ws, &["diff", "--cached", "--numstat"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| parse_numstat(&o.stdout))
        .unwrap_or_default();

    parse_porcelain_changes(
        &status.stdout,
        &unstaged_stats,
        &staged_stats,
        &prefix,
        source_filter,
    )
}

async fn get_diff(ws: &Path, arg0: &Value) -> Value {
    let path = arg0.get("path").and_then(Value::as_str).unwrap_or("").trim();
    if path.is_empty() {
        return json!({
            "path": "",
            "availability": "unavailable",
            "patch": null,
            "beforeContent": null,
            "afterContent": null,
            "summary": "No file path provided",
        });
    }
    let staged = arg0
        .get("staged")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| arg0.get("sourceId").and_then(Value::as_str) == Some("staged"));

    let diff_out = if staged {
        run_git(ws, &["diff", "--cached", "--no-color", "--", path]).await
    } else {
        run_git(ws, &["diff", "--no-color", "--", path]).await
    };

    let mut patch = match diff_out {
        Ok(o) if o.code == 0 => o.stdout,
        _ => String::new(),
    };
    let is_binary = patch.contains("Binary files ") || patch.contains("GIT binary patch");
    if is_binary {
        return json!({
            "path": path,
            "availability": "binary",
            "patch": null,
            "beforeContent": null,
            "afterContent": null,
            "summary": "Binary file differs",
        });
    }

    let before_spec = if staged {
        format!("HEAD:{path}")
    } else {
        format!(":{path}")
    };
    let before = run_git(ws, &["show", &before_spec])
        .await
        .ok()
        .filter(|o| o.code == 0 && o.stdout.len() <= MAX_DIFF_BYTES)
        .map(|o| o.stdout);

    let after = if staged {
        run_git(ws, &["show", &format!(":{path}")])
            .await
            .ok()
            .filter(|o| o.code == 0 && o.stdout.len() <= MAX_DIFF_BYTES)
            .map(|o| o.stdout)
    } else {
        std::fs::read(ws.join(path))
            .ok()
            .filter(|b| b.len() <= MAX_DIFF_BYTES && !b.contains(&0))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };

    if patch.len() > MAX_DIFF_BYTES {
        patch.truncate(MAX_DIFF_BYTES);
        return json!({
            "path": path,
            "availability": "truncated",
            "patch": patch,
            "beforeContent": null,
            "afterContent": null,
            "summary": "Diff truncated at 512 KB",
        });
    }

    if patch.is_empty() && before.is_none() && after.is_none() {
        return json!({
            "path": path,
            "availability": "unavailable",
            "patch": null,
            "beforeContent": null,
            "afterContent": null,
        });
    }

    json!({
        "path": path,
        "availability": "patch",
        "patch": if patch.is_empty() { Value::Null } else { Value::String(patch) },
        "beforeContent": before,
        "afterContent": after,
    })
}

async fn get_identity(ws: &Path) -> Value {
    let name = run_git(ws, &["config", "--show-origin", "user.name"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout.trim().to_string());
    let email = run_git(ws, &["config", "--show-origin", "user.email"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout.trim().to_string());

    let split_origin = |raw: Option<String>| -> (Option<String>, Option<String>) {
        let Some(s) = raw else { return (None, None) };
        if let Some((src, val)) = s.split_once('\t') {
            (Some(val.trim().to_string()), Some(src.trim().to_string()))
        } else if !s.is_empty() {
            (Some(s), None)
        } else {
            (None, None)
        }
    };
    let (user_name, name_source) = split_origin(name);
    let (user_email, email_source) = split_origin(email);
    json!({
        "userName": user_name,
        "userEmail": user_email,
        "nameSource": name_source,
        "emailSource": email_source,
    })
}

async fn get_commit_graph(ws: &Path, arg0: &Value) -> Value {
    let max_count = arg0
        .get("maxCount")
        .and_then(Value::as_u64)
        .unwrap_or(40)
        .clamp(1, 200);
    let skip = arg0.get("skip").and_then(Value::as_u64).unwrap_or(0);
    let limit_arg = format!("-n{}", max_count + 1);
    let skip_arg = format!("--skip={skip}");
    let out = match run_git(
        ws,
        &[
            "log",
            &limit_arg,
            &skip_arg,
            "--format=%H\x1f%P\x1f%D\x1f%s\x1f%an\x1f%at",
        ],
    )
    .await
    {
        Ok(o) if o.code == 0 => o.stdout,
        _ => return json!({ "commits": [], "hasMore": false }),
    };

    let mut commits = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('\x1f').collect();
        if parts.len() < 6 {
            continue;
        }
        let hash = parts[0].trim();
        let parents: Vec<String> = parts[1]
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let mut refs = Vec::new();
        for token in parts[2].split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(branch) = token.strip_prefix("HEAD -> ") {
                refs.push(json!({ "name": "HEAD", "kind": "head" }));
                refs.push(json!({ "name": branch.trim(), "kind": "branch" }));
            } else if token == "HEAD" {
                refs.push(json!({ "name": "HEAD", "kind": "head" }));
            } else if let Some(tag) = token.strip_prefix("tag: ") {
                refs.push(json!({ "name": tag.trim(), "kind": "tag" }));
            } else if token.contains('/') {
                refs.push(json!({ "name": token, "kind": "remote" }));
            } else {
                refs.push(json!({ "name": token, "kind": "branch" }));
            }
        }
        let subject = parts[3].to_string();
        let author = Some(parts[4].to_string()).filter(|s| !s.is_empty());
        let ts_ms = parts[5].trim().parse::<i64>().ok().map(|s| s * 1000);
        commits.push(json!({
            "hash": hash,
            "parents": parents,
            "refs": refs,
            "subject": subject,
            "authorName": author,
            "authoredAtMs": ts_ms,
        }));
    }
    let has_more = commits.len() > max_count as usize;
    commits.truncate(max_count as usize);
    json!({ "commits": commits, "hasMore": has_more })
}

async fn get_branch_comparison(ws: &Path) -> Value {
    let head = run_git(ws, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout.trim().to_string());
    let upstream = run_git(
        ws,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"],
    )
    .await
    .ok()
    .filter(|o| o.code == 0)
    .map(|o| o.stdout.trim().to_string());

    let Some(base_ref) = upstream else {
        return json!({
            "baseRef": null,
            "headRef": head,
            "comparisonLabel": null,
            "changes": [],
        });
    };

    let range = format!("{base_ref}...HEAD");
    let mut changes = Vec::new();
    if let Ok(ns) = run_git(ws, &["diff", "--numstat", &range]).await
        && ns.code == 0
    {
        for (path, (added, removed)) in parse_numstat(&ns.stdout) {
            changes.push(json!({
                "path": path,
                "repoRelativePath": path,
                "workspaceRelativePath": path,
                "kind": "modified",
                "section": "branch",
                "added": added,
                "removed": removed,
                "isStaged": false,
                "isUntracked": false,
                "isConflicted": false,
            }));
        }
    }
    let label = head
        .as_deref()
        .map(|h| format!("{base_ref}...{h}"))
        .unwrap_or_else(|| range.clone());
    json!({
        "baseRef": base_ref,
        "headRef": head,
        "comparisonLabel": label,
        "changes": changes,
    })
}

fn extract_paths(arg0: &Value) -> Vec<String> {
    arg0.get("paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) async fn handle_git(
    method: &str,
    arg: &Value,
    default_workspace: &Path,
) -> Result<Value, String> {
    let arg0 = arg.as_array().and_then(|a| a.first()).unwrap_or(arg);
    let ws = resolve_workspace(arg0, default_workspace);

    match method {
        "getRepositorySummary" => Ok(repo_summary(&ws).await),
        "getWorkspaceRepositoryInfo" => Ok(workspace_repo_info(&ws).await),
        "getLocalBranches" => Ok(local_branches(&ws).await),
        "getCommitGraph" => Ok(get_commit_graph(&ws, arg0).await),
        "getChanges" => {
            let source = arg0.get("sourceId").and_then(Value::as_str);
            Ok(Value::Array(get_changes(&ws, source).await))
        }
        "getIgnoredPaths" => {
            let paths = extract_paths(arg0);
            if paths.is_empty() {
                return Ok(json!([]));
            }
            let mut args = vec!["check-ignore", "--"];
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            args.extend(refs);
            match run_git(&ws, &args).await {
                Ok(o) => {
                    let ignored: Vec<Value> = o
                        .stdout
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| Value::String(s.to_string()))
                        .collect();
                    Ok(Value::Array(ignored))
                }
                Err(_) => Ok(json!([])),
            }
        }
        "getDiff" => Ok(get_diff(&ws, arg0).await),
        "getBranchComparison" => Ok(get_branch_comparison(&ws).await),
        "getIdentity" => Ok(get_identity(&ws).await),
        "refresh" => {
            let summary = repo_summary(&ws).await;
            let include_identity = arg0
                .get("includeIdentity")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_cmp = arg0
                .get("includeBranchComparison")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let is_repo = summary
                .get("isRepository")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (unstaged, staged) = if is_repo {
                (
                    get_changes(&ws, Some("unstaged")).await,
                    get_changes(&ws, Some("staged")).await,
                )
            } else {
                (Vec::new(), Vec::new())
            };
            let identity = if include_identity && is_repo {
                Some(get_identity(&ws).await)
            } else {
                None
            };
            let comparison = if include_cmp && is_repo {
                Some(get_branch_comparison(&ws).await)
            } else {
                None
            };
            Ok(json!({
                "summary": summary,
                "identity": identity,
                "unstagedChanges": unstaged,
                "stagedChanges": staged,
                "branchComparison": comparison,
                "branchComparisonError": null,
            }))
        }
        "stagePaths" => {
            let paths = extract_paths(arg0);
            if !paths.is_empty() {
                let mut args = vec!["add", "--"];
                let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
                args.extend(refs);
                let out = run_git(&ws, &args).await?;
                if out.code != 0 {
                    return Err(out.stderr.trim().to_string());
                }
            }
            Ok(Value::Null)
        }
        "unstagePaths" => {
            let paths = extract_paths(arg0);
            if !paths.is_empty() {
                let mut args = vec!["reset", "HEAD", "--"];
                let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
                args.extend(refs);
                let out = run_git(&ws, &args).await?;
                if out.code != 0 {
                    return Err(out.stderr.trim().to_string());
                }
            }
            Ok(Value::Null)
        }
        "discardPaths" => {
            let paths = extract_paths(arg0);
            if !paths.is_empty() {
                let mut args = vec!["checkout", "--"];
                let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
                args.extend(refs);
                let out = run_git(&ws, &args).await?;
                if out.code != 0 {
                    return Err(out.stderr.trim().to_string());
                }
            }
            Ok(Value::Null)
        }
        "switchBranch" | "createBranchAndSwitch" => {
            let branch = arg0
                .get("branchName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let creating = method == "createBranchAndSwitch";
            let action = if creating {
                "create-and-switch"
            } else {
                "switch"
            };
            if branch.is_empty() {
                return Ok(json!({
                    "ok": false,
                    "action": action,
                    "branchName": null,
                    "didChange": false,
                    "created": false,
                    "summary": repo_summary(&ws).await,
                    "issues": [{ "code": "invalid-branch-name", "message": "Branch name is empty" }],
                }));
            }
            let out = if creating {
                run_git(&ws, &["checkout", "-b", branch]).await
            } else {
                run_git(&ws, &["checkout", branch]).await
            };
            match out {
                Ok(o) if o.code == 0 => Ok(json!({
                    "ok": true,
                    "action": action,
                    "branchName": branch,
                    "didChange": true,
                    "created": creating,
                    "summary": repo_summary(&ws).await,
                    "issues": [],
                })),
                Ok(o) => Ok(json!({
                    "ok": false,
                    "action": action,
                    "branchName": branch,
                    "didChange": false,
                    "created": false,
                    "summary": repo_summary(&ws).await,
                    "issues": [{ "code": "unknown", "message": o.stderr.trim() }],
                })),
                Err(e) => Ok(json!({
                    "ok": false,
                    "action": action,
                    "branchName": branch,
                    "didChange": false,
                    "created": false,
                    "summary": repo_summary(&ws).await,
                    "issues": [{ "code": "unknown", "message": e }],
                })),
            }
        }
        "commit" => {
            let msg = arg0
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if msg.is_empty() {
                return Err("Commit message cannot be empty".into());
            }
            let out = run_git(&ws, &["commit", "-m", msg]).await?;
            if out.code != 0 {
                return Err(out.stderr.trim().to_string());
            }
            let hash = run_git(&ws, &["rev-parse", "HEAD"])
                .await
                .ok()
                .filter(|o| o.code == 0)
                .map(|o| o.stdout.trim().to_string());
            Ok(json!({ "ok": true, "commitHash": hash }))
        }
        "push" => {
            let out = run_git(&ws, &["push"]).await?;
            if out.code != 0 {
                return Err(out.stderr.trim().to_string());
            }
            Ok(json!({ "ok": true }))
        }
        _ => Ok(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_staged_unstaged_and_untracked() {
        let raw = "M  src/main.rs\n M src/web.rs\n?? notes.txt\n";
        let mut unstaged = HashMap::new();
        unstaged.insert("src/web.rs".into(), (4, 1));
        let mut staged = HashMap::new();
        staged.insert("src/main.rs".into(), (2, 0));

        let changes = parse_porcelain_changes(raw, &unstaged, &staged, "", None);
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0]["path"], "src/main.rs");
        assert_eq!(changes[0]["isStaged"], true);
        assert_eq!(changes[0]["added"], 2);
        assert_eq!(changes[1]["path"], "src/web.rs");
        assert_eq!(changes[1]["section"], "unstaged");
        assert_eq!(changes[1]["removed"], 1);
        assert_eq!(changes[2]["path"], "notes.txt");
        assert_eq!(changes[2]["isUntracked"], true);
    }

    #[tokio::test]
    async fn non_git_directory_returns_is_repository_false() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let summary = handle_git("getRepositorySummary", &json!([]), tmp.path())
            .await
            .expect("summary");
        assert_eq!(summary["isRepository"], false);
    }
}
