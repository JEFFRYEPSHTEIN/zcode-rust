mod step_store;
pub use step_store::StepStore;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchReplaceBlock {
    pub search: String,
    pub replace: String,
}

/// Применяет последовательность блоков `SearchReplaceBlock` к тексту `original`.
/// 1. Ищет единственное точное вхождение `search` (с нормализацией `\r\n` ↔ `\n`).
/// 2. Fallback: построчное сравнение с нормализованными пробелами.
/// 3. Возвращает ошибку, если блок пуст, не найден или найден 2+ раз.
pub fn apply_search_replace(
    original: &str,
    blocks: &[SearchReplaceBlock],
) -> Result<String, String> {
    if blocks.is_empty() {
        return Ok(original.to_string());
    }

    let uses_crlf = original.contains("\r\n");
    let mut working = normalize_newlines(original);

    for (idx, block) in blocks.iter().enumerate() {
        let block_num = idx + 1;
        let search_norm = normalize_newlines(&block.search);
        let replace_norm = normalize_newlines(&block.replace);

        if search_norm.is_empty() {
            return Err(format!(
                "Block #{block_num}: 'search' section cannot be empty"
            ));
        }

        let exact_ranges = find_exact_occurrences(&working, &search_norm);
        match exact_ranges.len() {
            1 => {
                let (start, end) = exact_ranges[0];
                working.replace_range(start..end, &replace_norm);
                continue;
            }
            n if n > 1 => {
                return Err(format!(
                    "Block #{block_num}: ambiguous exact match ({n} occurrences found) for:\n{}",
                    preview_snippet(&search_norm)
                ));
            }
            _ => {}
        }

        let ws_ranges = find_whitespace_normalized_line_occurrences(&working, &search_norm);
        match ws_ranges.len() {
            1 => {
                let (start, end) = ws_ranges[0];
                working.replace_range(start..end, &replace_norm);
            }
            0 => {
                return Err(format!(
                    "Block #{block_num}: search block not found in target content:\n{}",
                    preview_snippet(&search_norm)
                ));
            }
            n => {
                return Err(format!(
                    "Block #{block_num}: ambiguous whitespace-normalized match ({n} occurrences found) for:\n{}",
                    preview_snippet(&search_norm)
                ));
            }
        }
    }

    if uses_crlf {
        Ok(working.replace('\n', "\r\n"))
    } else {
        Ok(working)
    }
}

/// Генерирует компактный unified diff (`--- a/<path>`, `+++ b/<path>`, `@@ ... @@`).
pub fn unified_diff(path: &str, before: &str, after: &str, context_lines: usize) -> String {
    let before_norm = normalize_newlines(before);
    let after_norm = normalize_newlines(after);

    if before_norm == after_norm {
        return String::new();
    }

    let clean_path = path.trim_start_matches("./").trim_start_matches('/');
    let display_path = if clean_path.is_empty() {
        "file"
    } else {
        clean_path
    };

    let old_lines = split_diff_lines(&before_norm);
    let new_lines = split_diff_lines(&after_norm);

    let edits = compute_line_edits(&old_lines, &new_lines);
    let hunks = group_edits_into_hunks(&edits, context_lines);

    if hunks.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    out.push_str(&format!("--- a/{display_path}\n"));
    out.push_str(&format!("+++ b/{display_path}\n"));

    for hunk in hunks {
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
        ));
        for op in hunk.ops {
            match op {
                DiffOp::Equal(line) => {
                    out.push(' ');
                    out.push_str(line);
                    out.push('\n');
                }
                DiffOp::Delete(line) => {
                    out.push('-');
                    out.push_str(line);
                    out.push('\n');
                }
                DiffOp::Insert(line) => {
                    out.push('+');
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }

    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    pub path: PathBuf,
    pub original_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointEntry {
    pub id: String,
    pub task_id: u64,
    pub created_at_secs: u64,
    pub snapshots: Vec<FileSnapshot>,
}

/// Потокобезопасное хранилище снимков файлов в памяти для быстрого отката правок агента.
#[derive(Clone, Default)]
pub struct CheckpointStore {
    entries: Arc<Mutex<HashMap<String, CheckpointEntry>>>,
    seq: Arc<AtomicU64>,
    expected: Arc<Mutex<HashMap<String, Vec<FileSnapshot>>>>,
}

impl CheckpointStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn create_checkpoint<I, P>(&self, task_id: u64, files: I) -> Result<String, String>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut snapshots = Vec::new();
        let mut seen = HashSet::new();

        for raw_path in files {
            let path = raw_path.as_ref().to_path_buf();
            if !seen.insert(path.clone()) {
                continue;
            }

            let original_bytes = match tokio::fs::read(&path).await {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    return Err(format!(
                        "Failed reading '{}' while creating checkpoint: {e}",
                        path.display()
                    ));
                }
            };

            snapshots.push(FileSnapshot {
                path,
                original_bytes,
            });
        }

        Ok(self.insert_snapshots(task_id, snapshots))
    }

    pub fn create_checkpoint_from_snapshots(
        &self,
        task_id: u64,
        snapshots: Vec<FileSnapshot>,
    ) -> String {
        self.insert_snapshots(task_id, snapshots)
    }

    fn insert_snapshots(&self, task_id: u64, snapshots: Vec<FileSnapshot>) -> String {
        let num = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let id = format!("ckpt-{task_id}-{num}");

        let entry = CheckpointEntry {
            id: id.clone(),
            task_id,
            created_at_secs: now_secs,
            snapshots,
        };

        let mut guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.insert(id.clone(), entry);
        id
    }

    pub fn get_checkpoint(&self, checkpoint_id: &str) -> Option<CheckpointEntry> {
        let guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(checkpoint_id).cloned()
    }

    pub fn list_task_checkpoints(&self, task_id: u64) -> Vec<CheckpointEntry> {
        let guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut list: Vec<CheckpointEntry> = guard
            .values()
            .filter(|e| e.task_id == task_id)
            .cloned()
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    // Legacy callers must seal the exact postimages at the point of mutation.
    // A preimage on its own cannot justify overwriting a user's current file.
    pub async fn seal_checkpoint(&self, checkpoint_id: &str) -> Result<(), String> {
        let entry = self.get_checkpoint(checkpoint_id).ok_or("Unknown checkpoint")?;
        let mut files = Vec::new();
        for snap in entry.snapshots {
            let bytes = step_store::read_file(&snap.path)?;
            files.push(FileSnapshot { path: snap.path, original_bytes: bytes });
        }
        let mut guard = self.expected.lock().map_err(|_| "Checkpoint lock")?;
        if guard.contains_key(checkpoint_id) {
            return Err("Checkpoint already sealed".into());
        }
        guard.insert(checkpoint_id.to_string(), files);
        Ok(())
    }

    pub async fn rollback(&self, checkpoint_id: &str) -> Result<Vec<PathBuf>, String> {
        let entry = self
            .get_checkpoint(checkpoint_id)
            .ok_or_else(|| format!("Checkpoint '{checkpoint_id}' not found"))?;

        let files = self.expected.lock().map_err(|_| "Checkpoint lock")?
            .get(checkpoint_id).cloned().ok_or("Cannot roll back unsealed checkpoint")?;
        for file in files {
            if step_store::read_file(&file.path)? != file.original_bytes {
                return Err(format!("Manual edit detected: {}", file.path.display()));
            }
        }
        let mut restored_paths = Vec::with_capacity(entry.snapshots.len());

        for snap in &entry.snapshots {
            match &snap.original_bytes {
                Some(bytes) => {
                    atomic_write_file(&snap.path, bytes).await?;
                }
                None => match tokio::fs::remove_file(&snap.path).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(format!(
                            "Failed removing newly created file '{}' during rollback: {e}",
                            snap.path.display()
                        ));
                    }
                },
            }
            restored_paths.push(snap.path.clone());
        }

        self.remove_checkpoint(checkpoint_id);
        Ok(restored_paths)
    }

    pub fn remove_checkpoint(&self, checkpoint_id: &str) -> bool {
        if let Ok(mut expected) = self.expected.lock() {
            expected.remove(checkpoint_id);
        }
        let mut guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(checkpoint_id).is_some()
    }
}

fn normalize_newlines(s: &str) -> String {
    if s.contains("\r\n") {
        s.replace("\r\n", "\n")
    } else {
        s.to_string()
    }
}

fn find_exact_occurrences(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        matches.push((start, end));
        let step = haystack[start..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        offset = start + step;
    }
    matches
}

#[derive(Debug)]
struct LineSpan {
    start: usize,
    content_end: usize,
    norm: String,
}

fn split_line_spans(text: &str) -> Vec<LineSpan> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut cursor = 0;
    for raw_segment in text.split_inclusive('\n') {
        let start = cursor;
        let full_end = start + raw_segment.len();
        let content_str = raw_segment.strip_suffix('\n').unwrap_or(raw_segment);
        let content_end = start + content_str.len();
        spans.push(LineSpan {
            start,
            content_end,
            norm: collapse_line_whitespace(content_str),
        });
        cursor = full_end;
    }
    spans
}

fn collapse_line_whitespace(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for word in line.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn find_whitespace_normalized_line_occurrences(
    haystack: &str,
    needle: &str,
) -> Vec<(usize, usize)> {
    let needle_trimmed = needle.strip_suffix('\n').unwrap_or(needle);
    let needle_has_trailing_newline = needle.ends_with('\n');

    let hay_lines = split_line_spans(haystack);
    let needle_norms: Vec<String> = needle_trimmed
        .split('\n')
        .map(collapse_line_whitespace)
        .collect();

    if needle_norms.is_empty() || needle_norms.len() > hay_lines.len() {
        return Vec::new();
    }

    if needle_norms.iter().all(String::is_empty) {
        return Vec::new();
    }

    let win_len = needle_norms.len();
    let mut matches = Vec::new();

    for start_idx in 0..=(hay_lines.len() - win_len) {
        let mut all_eq = true;
        for k in 0..win_len {
            if hay_lines[start_idx + k].norm != needle_norms[k] {
                all_eq = false;
                break;
            }
        }
        if all_eq {
            let byte_start = hay_lines[start_idx].start;
            let last_line = &hay_lines[start_idx + win_len - 1];
            let mut byte_end = last_line.content_end;
            if needle_has_trailing_newline
                && byte_end < haystack.len()
                && haystack.as_bytes()[byte_end] == b'\n'
            {
                byte_end += 1;
            }
            matches.push((byte_start, byte_end));
        }
    }

    matches
}

fn preview_snippet(text: &str) -> String {
    let mut lines = text.lines();
    let mut out = Vec::new();
    for _ in 0..4 {
        if let Some(l) = lines.next() {
            out.push(format!("  | {l}"));
        } else {
            break;
        }
    }
    if lines.next().is_some() {
        out.push("  | ...".to_string());
    }
    out.join("\n")
}

fn split_diff_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let body = s.strip_suffix('\n').unwrap_or(s);
    body.split('\n').collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

struct DiffHunk<'a> {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    ops: Vec<DiffOp<'a>>,
}

fn compute_line_edits<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }

    let mut old_end = old.len();
    let mut new_end = new.len();
    while old_end > prefix && new_end > prefix && old[old_end - 1] == new[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let mut ops = Vec::with_capacity(old.len() + new.len());
    for &line in &old[..prefix] {
        ops.push(DiffOp::Equal(line));
    }

    let old_mid = &old[prefix..old_end];
    let new_mid = &new[prefix..new_end];

    let n = old_mid.len();
    let m = new_mid.len();

    if n.saturating_mul(m) <= 4_000_000 {
        let cols = m + 1;
        let mut dp = vec![0u32; (n + 1) * cols];

        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }

        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if old_mid[i] == new_mid[j] {
                ops.push(DiffOp::Equal(old_mid[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push(DiffOp::Delete(old_mid[i]));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(new_mid[j]));
                j += 1;
            }
        }
        while i < n {
            ops.push(DiffOp::Delete(old_mid[i]));
            i += 1;
        }
        while j < m {
            ops.push(DiffOp::Insert(new_mid[j]));
            j += 1;
        }
    } else {
        for &line in old_mid {
            ops.push(DiffOp::Delete(line));
        }
        for &line in new_mid {
            ops.push(DiffOp::Insert(line));
        }
    }

    for &line in &old[old_end..] {
        ops.push(DiffOp::Equal(line));
    }

    ops
}

fn group_edits_into_hunks<'a>(edits: &[DiffOp<'a>], context: usize) -> Vec<DiffHunk<'a>> {
    let change_indices: Vec<usize> = edits
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect();

    if change_indices.is_empty() {
        return Vec::new();
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut cur_start = change_indices[0].saturating_sub(context);
    let mut cur_end = (change_indices[0] + context + 1).min(edits.len());

    for &chg_idx in &change_indices[1..] {
        let next_start = chg_idx.saturating_sub(context);
        let next_end = (chg_idx + context + 1).min(edits.len());
        if next_start <= cur_end {
            cur_end = cur_end.max(next_end);
        } else {
            ranges.push((cur_start, cur_end));
            cur_start = next_start;
            cur_end = next_end;
        }
    }
    ranges.push((cur_start, cur_end));

    let mut old_line_at = Vec::with_capacity(edits.len() + 1);
    let mut new_line_at = Vec::with_capacity(edits.len() + 1);
    let (mut o_pos, mut n_pos) = (1usize, 1usize);

    for op in edits {
        old_line_at.push(o_pos);
        new_line_at.push(n_pos);
        match op {
            DiffOp::Equal(_) => {
                o_pos += 1;
                n_pos += 1;
            }
            DiffOp::Delete(_) => {
                o_pos += 1;
            }
            DiffOp::Insert(_) => {
                n_pos += 1;
            }
        }
    }

    let mut hunks = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let slice = &edits[start..end];
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_) | DiffOp::Delete(_)))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_) | DiffOp::Insert(_)))
            .count();

        let old_start = if old_count == 0 {
            0
        } else {
            old_line_at[start]
        };
        let new_start = if new_count == 0 {
            0
        } else {
            new_line_at[start]
        };

        hunks.push(DiffHunk {
            old_start,
            old_count,
            new_start,
            new_count,
            ops: slice.to_vec(),
        });
    }

    hunks
}

async fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Invalid file path '{}'", path.display()))?;
    if !parent.as_os_str().is_empty() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed creating directory '{}': {e}", parent.display()))?;
    }

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("ckpt.dat");
    let tmp_path = parent.join(format!(".{base}.ckpt_tmp.{pid}.{nonce}"));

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
            "Failed replacing '{}' during rollback: {e}",
            path.display()
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("zcode_diff_test_{label}_{nanos}"))
    }

    #[test]
    fn exact_and_whitespace_fallback_search_replace() {
        let original = "fn add(a: i32, b: i32) -> i32 {\n    return   a + b;\n}\n";

        let blocks = vec![SearchReplaceBlock {
            search: "fn add(a: i32, b: i32) -> i32 {\n  return a + b;\n}".to_string(),
            replace: "pub const fn add(a: i32, b: i32) -> i32 {\n    a + b\n}".to_string(),
        }];

        let patched = apply_search_replace(original, &blocks);
        assert_eq!(
            patched.as_deref(),
            Ok("pub const fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n")
        );
    }

    #[test]
    fn rejects_missing_or_ambiguous_blocks() {
        let dup_code = "let x = 1;\nprintln!(\"{x}\");\nlet x = 1;\n";

        let ambiguous = apply_search_replace(
            dup_code,
            &[SearchReplaceBlock {
                search: "let x = 1;".to_string(),
                replace: "let x = 2;".to_string(),
            }],
        );
        assert!(ambiguous.is_err());
        if let Err(msg) = ambiguous {
            assert!(msg.contains("ambiguous"));
            assert!(msg.contains("2 occurrences"));
        }

        let missing = apply_search_replace(
            dup_code,
            &[SearchReplaceBlock {
                search: "let z = 999;".to_string(),
                replace: "let z = 0;".to_string(),
            }],
        );
        assert!(missing.is_err());
        if let Err(msg) = missing {
            assert!(msg.contains("not found"));
        }
    }

    #[test]
    fn unified_diff_generates_compact_headers_and_hunks() {
        let before = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let after = "line1\nline2_mod\nline3\nline4\nline5\nline6\nline7\nline8_mod\n";

        let diff = unified_diff("src/lib.rs", before, after, 1);
        assert!(diff.starts_with("--- a/src/lib.rs\n+++ b/src/lib.rs\n"));
        assert!(diff.contains("@@ -1,3 +1,3 @@\n line1\n-line2\n+line2_mod\n line3\n"));
        assert!(diff.contains("@@ -7,2 +7,2 @@\n line7\n-line8\n+line8_mod\n"));

        assert!(unified_diff("src/lib.rs", before, before, 3).is_empty());
    }

    #[tokio::test]
    async fn checkpoint_store_restores_modified_and_removes_newly_created_files() {
        let dir = unique_temp_dir("ckpt");
        let _ = tokio::fs::create_dir_all(&dir).await;

        let existing_file = dir.join("config.toml");
        let created_later_file = dir.join("generated.rs");

        assert!(tokio::fs::write(&existing_file, b"version = 1\n")
            .await
            .is_ok());

        let store = CheckpointStore::new();
        let ckpt_res = store
            .create_checkpoint(42, [&existing_file, &created_later_file])
            .await;
        assert!(ckpt_res.is_ok());
        let ckpt_id = ckpt_res.unwrap_or_default();

        assert!(tokio::fs::write(&existing_file, b"version = 999\nbroken = true\n")
            .await
            .is_ok());
        assert!(tokio::fs::write(&created_later_file, b"pub fn temp() {}\n")
            .await
            .is_ok());

        assert!(store.rollback(&ckpt_id).await.is_err());
        store.seal_checkpoint(&ckpt_id).await.unwrap();
        let rolled = store.rollback(&ckpt_id).await;
        assert!(rolled.is_ok());
        assert_eq!(rolled.unwrap_or_default().len(), 2);

        let restored_text = tokio::fs::read_to_string(&existing_file)
            .await
            .unwrap_or_default();
        assert_eq!(restored_text, "version = 1\n");
        assert!(!created_later_file.exists());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
