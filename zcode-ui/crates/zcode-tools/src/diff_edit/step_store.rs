//! Run-scoped snapshots. A manifest and the intended rollback are atomically
//! replaced, so a failed multi-file restore can safely resume on explicit retry.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, String>;
type Blob = Option<Image>;
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
struct Image {
    id: u64,
    checksum: u64,
}

// Stable on-disk corruption check. Rollback conflicts use full byte comparisons.
fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325_u64, |sum, b| {
        (sum ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}
const MAX_FILE: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct StepStore {
    workspace: PathBuf,
    root: PathBuf,
    state: PathBuf,
    dir: PathBuf,
    task_id: u64,
    run_id: u64,
}
#[derive(Serialize, Deserialize)]
struct Manifest {
    root: PathBuf,
    task_id: u64,
    run_id: u64,
    seq: u64,
    steps: BTreeMap<usize, Step>,
    restoring: Option<usize>,
}
#[derive(Serialize, Deserialize, Default)]
struct Step {
    partial: bool,
    changes: BTreeMap<PathBuf, Change>,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Change {
    before: Blob,
    after: Blob,
    pending: bool,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn is_link(m: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Reject NTFS junctions, mount points and other reparse points as well.
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    m.is_symlink()
}

fn info(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) if is_link(&m) => Err(format!(
            "Checkpoint cannot follow links: {}",
            path.display()
        )),
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(e)),
    }
}

pub(super) fn read_file(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(m) = info(path)? else {
        return Ok(None);
    };
    if !m.is_file() || m.len() > MAX_FILE {
        return Err(format!("Unsupported snapshot file: {}", path.display()));
    }
    fs::read(path).map(Some).map_err(err)
}

fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_file_name(format!(".zcode-{}-{ts}.tmp", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let perms = info(path)?.map(|m| m.permissions());
    let mut file = opts.open(&tmp).map_err(err)?;
    let result = (|| {
        file.write_all(bytes)?;
        if let Some(p) = perms {
            file.set_permissions(p)?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(tmp);
        return Err(err(e));
    }
    Ok(())
}

impl StepStore {
    pub fn new(state_dir: &Path, workspace_root: &Path, task_id: u64, run_id: u64) -> Result<Self> {
        fs::create_dir_all(state_dir).map_err(err)?;
        let state = state_dir.canonicalize().map_err(err)?;
        let root = workspace_root.canonicalize().map_err(err)?;
        let mut dir = state.clone();
        for part in [
            "checkpoints".to_string(),
            format!("task-{task_id}"),
            format!("run-{run_id}"),
        ] {
            dir.push(part);
            if info(&dir)?.is_none() {
                fs::create_dir_all(&dir).map_err(err)?;
            }
            if !info(&dir)?.is_some_and(|m| m.is_dir()) {
                return Err("Invalid checkpoint directory".into());
            }
        }
        let store = Self {
            workspace: workspace_root.into(),
            root,
            state,
            dir,
            task_id,
            run_id,
        };
        let (_guard, manifest) = store.open()?;
        if manifest.is_none() {
            store.save(&Manifest {
                root: store.root.clone(),
                task_id,
                run_id,
                steps: BTreeMap::new(),
                seq: 0,
                restoring: None,
            })?;
        }
        Ok(store)
    }

    fn open(&self) -> Result<(File, Option<Manifest>)> {
        if self.dir.canonicalize().map_err(err)? != self.dir
            || self.workspace.canonicalize().map_err(err)? != self.root
        {
            return Err("Workspace or checkpoint directory moved".into());
        }
        let lock_path = self.state.join("checkpoints/lock");
        info(&lock_path)?;
        let guard = OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(false)
            .create(true)
            .open(lock_path)
            .map_err(err)?;
        guard.lock().map_err(err)?;
        let Some(data) = read_file(&self.dir.join("manifest.json"))? else {
            return Ok((guard, None));
        };
        let manifest: Manifest = serde_json::from_slice(&data).map_err(err)?;
        if manifest.root != self.root
            || manifest.task_id != self.task_id
            || manifest.run_id != self.run_id
        {
            return Err("Checkpoint scope mismatch".into());
        }
        Ok((guard, Some(manifest)))
    }
    fn load(&self) -> Result<(File, Manifest)> {
        let (guard, m) = self.open()?;
        Ok((guard, m.ok_or("Missing checkpoint manifest")?))
    }
    fn save(&self, m: &Manifest) -> Result<()> {
        replace(
            &self.dir.join("manifest.json"),
            &serde_json::to_vec(m).map_err(err)?,
        )
    }
    fn relative(&self, raw: &Path) -> Result<PathBuf> {
        let raw_str = raw.to_str().ok_or("Non-UTF8 checkpoint path")?.trim();
        let raw = Path::new(raw_str);
        let owned_rel: PathBuf;
        let path: &Path = if raw.is_absolute() {
            if let Ok(stripped) = raw
                .strip_prefix(&self.workspace)
                .or_else(|_| raw.strip_prefix(&self.root))
            {
                stripped
            } else {
                // On Windows, `canonicalize()` produces `\\?\` verbatim prefixes and drive letters
                // may differ in case or slash style (`/` vs `\`). Normalize before rejecting.
                let norm = |p: &Path| -> String {
                    let s = p.to_string_lossy().replace('/', "\\");
                    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
                    s.trim_end_matches('\\').to_owned()
                };
                let raw_n = norm(raw);
                let ws_n = norm(&self.workspace);
                let root_n = norm(&self.root);
                let strip_ci = |full: &str, base: &str| -> Option<PathBuf> {
                    if cfg!(windows) {
                        let f_lc = full.to_ascii_lowercase();
                        let b_lc = base.to_ascii_lowercase();
                        if f_lc == b_lc {
                            return Some(PathBuf::new());
                        }
                        if f_lc.starts_with(&b_lc)
                            && full.as_bytes().get(base.len()) == Some(&b'\\')
                        {
                            return Some(PathBuf::from(&full[base.len() + 1..]));
                        }
                        None
                    } else {
                        Path::new(full).strip_prefix(base).ok().map(PathBuf::from)
                    }
                };
                owned_rel = strip_ci(&raw_n, &ws_n)
                    .or_else(|| strip_ci(&raw_n, &root_n))
                    .ok_or("Outside workspace")?;
                &owned_rel
            }
        } else {
            raw
        };
        let mut clean = PathBuf::new();
        let mut cursor = self.root.clone();
        for part in path.components() {
            if part == Component::CurDir {
                continue;
            }
            let Component::Normal(name) = part else {
                return Err("Invalid checkpoint path".into());
            };
            let text = name.to_str().ok_or("Non-UTF8 checkpoint path")?;
            if text.eq_ignore_ascii_case(".git")
                || text.eq_ignore_ascii_case(".state")
                || text.contains(':')
                || text.ends_with([' ', '.'])
            {
                return Err("Protected checkpoint path".into());
            }
            cursor.push(name);
            clean.push(name);
            if info(&cursor)?.is_some() {
                let resolved = cursor.canonicalize().map_err(err)?;
                if !resolved.starts_with(&self.root) || resolved.starts_with(&self.state) {
                    return Err("Checkpoint path escapes workspace or targets private state".into());
                }
            }
        }
        if clean.as_os_str().is_empty() {
            return Err("Empty checkpoint path".into());
        }
        Ok(clean)
    }
    fn blob(&self, id: Blob) -> Result<Option<Vec<u8>>> {
        let Some(image) = id else { return Ok(None) };
        let bytes = read_file(&self.dir.join(format!("{}.bin", image.id)))?
            .ok_or("Missing checkpoint data")?;
        if checksum(&bytes) != image.checksum {
            return Err("Corrupt checkpoint data".into());
        }
        Ok(Some(bytes))
    }
    fn capture(&self, m: &mut Manifest, data: Option<Vec<u8>>) -> Result<Blob> {
        let Some(bytes) = data else { return Ok(None) };
        m.seq = m.seq.checked_add(1).ok_or("Checkpoint overflow")?;
        replace(&self.dir.join(format!("{}.bin", m.seq)), &bytes)?;
        Ok(Some(Image {
            id: m.seq,
            checksum: checksum(&bytes),
        }))
    }
    pub fn before(&self, step: usize, path: &Path) -> Result<()> {
        let (_guard, mut m) = self.load()?;
        if m.restoring.is_some() {
            return Err("Resume interrupted rollback first".into());
        }
        let rel = self.relative(path)?;
        let bytes = read_file(&self.root.join(&rel))?;
        let prev = m.steps.get(&step).and_then(|s| s.changes.get(&rel));
        let before = if let Some(c) = prev {
            if c.pending || self.blob(c.after)? != bytes {
                return Err(format!("Concurrent edit: {}", rel.display()));
            }
            c.before
        } else {
            self.capture(&mut m, bytes)?
        };
        m.steps.entry(step).or_default().changes.insert(
            rel,
            Change {
                before,
                after: None,
                pending: true,
            },
        );
        self.save(&m)
    }
    pub fn after(&self, step: usize, path: &Path) -> Result<()> {
        let (_guard, mut m) = self.load()?;
        if m.restoring.is_some() {
            return Err("Resume interrupted rollback first".into());
        }
        let rel = self.relative(path)?;
        let after = self.capture(&mut m, read_file(&self.root.join(&rel))?)?;
        let c = m
            .steps
            .get_mut(&step)
            .and_then(|s| s.changes.get_mut(&rel))
            .filter(|c| c.pending)
            .ok_or("No pending checkpoint")?;
        c.after = after;
        c.pending = false;
        self.save(&m)
    }
    pub fn mark_partial(&self, step: usize) -> Result<()> {
        let (_guard, mut m) = self.load()?;
        if m.restoring.is_some() {
            return Err("Resume interrupted rollback first".into());
        }
        m.steps.entry(step).or_default().partial = true;
        self.save(&m)
    }
    pub fn list(&self) -> Result<Vec<Value>> {
        let (_guard, m) = self.load()?;
        let mut paths = std::collections::BTreeSet::new();
        let mut partial = false;
        let mut out = vec![];
        for (step, entry) in m.steps.iter().rev() {
            partial |= entry.partial || entry.changes.values().any(|c| c.pending);
            paths.extend(entry.changes.keys());
            if m.restoring.is_none_or(|s| s == *step) {
                out.push(json!({"step":step,"paths":paths,"partial":partial,"interrupted":m.restoring.is_some()}));
            }
        }
        out.reverse();
        Ok(out)
    }
    /// Restore the first preimage of each path, provided every recorded
    /// postimage still matches the next preimage or the current file.
    pub fn rollback(&self, step: usize) -> Result<Vec<PathBuf>> {
        let (_guard, mut m) = self.load()?;
        if !m.steps.contains_key(&step) || m.restoring.is_some_and(|s| s != step) {
            return Err("Unknown or stale rollback step".into());
        }
        let mut plan = BTreeMap::<PathBuf, Change>::new();
        for (_, entry) in m.steps.range(step..).rev() {
            for (path, change) in &entry.changes {
                if change.pending {
                    return Err(format!("Unconfirmed operation: {}", path.display()));
                }
                if path.is_absolute() || &self.relative(path)? != path {
                    return Err("Invalid stored path".into());
                }
                let Some(merged) = plan.get_mut(path) else {
                    plan.insert(path.clone(), change.clone());
                    continue;
                };
                if self.blob(merged.before)? != self.blob(change.after)? {
                    return Err(format!("Intervening manual edit: {}", path.display()));
                }
                merged.before = change.before;
            }
        }
        if plan.is_empty() {
            return Err("No tracked files in this range".into());
        }
        // Preflight every file before changing any of them, including on retry.
        for (rel, c) in &plan {
            let actual = read_file(&self.root.join(rel))?;
            let intended = self.blob(c.before)?;
            if actual != self.blob(c.after)? && !(m.restoring == Some(step) && actual == intended) {
                return Err(format!(
                    "File changed after the agent edit: {}",
                    rel.display()
                ));
            }
        }
        m.restoring = Some(step);
        self.save(&m)?;
        for (rel, c) in &plan {
            let path = self.root.join(self.relative(rel)?);
            let actual = read_file(&path)?;
            let intended = self.blob(c.before)?;
            if actual == intended {
                continue;
            }
            if actual != self.blob(c.after)? {
                return Err(format!("Concurrent edit: {}", rel.display()));
            }
            if let Some(bytes) = intended {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(err)?;
                }
                self.relative(rel)?;
                replace(&path, &bytes)?;
            } else {
                fs::remove_file(path).map_err(err)?;
            }
        }
        m.steps.retain(|number, _| *number < step);
        m.restoring = None;
        self.save(&m)?;
        Ok(plan.into_keys().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restart_and_repeated_changes_preserve_prior_work() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        let c = root.path().join("c");
        let reopen = || StepStore::new(state.path(), root.path(), 5, 9).unwrap();
        let store = reopen();
        fs::write(&a, "manual").unwrap();
        fs::write(&c, "deleted").unwrap();
        for (step, content) in [(1, "one"), (1, "two"), (2, "three")] {
            store.before(step, &a).unwrap();
            fs::write(&a, content).unwrap();
            store.after(step, &a).unwrap();
        }
        store.before(2, &b).unwrap();
        fs::write(&b, "created").unwrap();
        store.after(2, &b).unwrap();
        store.before(2, &c).unwrap();
        fs::remove_file(&c).unwrap();
        store.after(2, &c).unwrap();
        store.mark_partial(3).unwrap();
        assert_eq!(store.list().unwrap()[0]["partial"], true);
        drop(store);
        assert_eq!(reopen().rollback(1).unwrap().len(), 3);
        assert_eq!(fs::read_to_string(a).unwrap(), "manual");
        assert!(!b.exists());
        assert_eq!(fs::read_to_string(c).unwrap(), "deleted");
        assert!(reopen().rollback(1).is_err());
    }
    #[test]
    fn manual_conflict_stops_entire_restore() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let st = StepStore::new(state.path(), root.path(), 1, 1).unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        for path in [&a, &b] {
            st.before(1, path).unwrap();
            fs::write(path, "agent").unwrap();
            st.after(1, path).unwrap();
        }
        fs::write(&b, "manual").unwrap();
        assert!(st.rollback(1).is_err());
        assert_eq!(fs::read_to_string(&a).unwrap(), "agent");
        assert_eq!(fs::read_to_string(&b).unwrap(), "manual");
        st.before(2, &b).unwrap();
        fs::write(&b, "later").unwrap();
        st.after(2, &b).unwrap();
        assert!(st.rollback(1).is_err());
        st.rollback(2).unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "manual");
    }
    #[test]
    fn interrupted_operation_and_scope_are_guarded() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let st = StepStore::new(state.path(), root.path(), 1, 1).unwrap();
        assert!(st.before(1, Path::new("../outside")).is_err());
        assert!(st.before(1, Path::new(".state/store.json")).is_err());
        assert!(st.before(1, Path::new(".git/config")).is_err());
        assert!(StepStore::new(state.path(), state.path(), 1, 1).is_err());
        st.before(1, Path::new("x")).unwrap();
        assert!(st.rollback(1).is_err());
        assert!(st.before(1, Path::new("x")).is_err());
    }
    #[test]
    fn retry_interrupted_rollback() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let st = StepStore::new(state.path(), root.path(), 1, 1).unwrap();
        for name in ["a", "b"] {
            st.before(1, Path::new(name)).unwrap();
            fs::write(root.path().join(name), "agent").unwrap();
            st.after(1, Path::new(name)).unwrap();
        }
        {
            let (_guard, mut manifest) = st.load().unwrap();
            manifest.restoring = Some(1);
            st.save(&manifest).unwrap();
            fs::remove_file(root.path().join("a")).unwrap();
        }
        let again = StepStore::new(state.path(), root.path(), 1, 1).unwrap();
        assert_eq!(again.list().unwrap()[0]["interrupted"], true);
        again.rollback(1).unwrap();
        assert!(!root.path().join("b").exists());
    }
    #[test]
    fn corrupt_blob_cannot_overwrite_current_file() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let st = StepStore::new(state.path(), root.path(), 1, 1).unwrap();
        let file = root.path().join("x");
        fs::write(&file, b"original").unwrap();
        st.before(1, &file).unwrap();
        fs::write(&file, b"current").unwrap();
        st.after(1, &file).unwrap();
        fs::write(st.dir.join("1.bin"), b"broken").unwrap();
        assert!(st.rollback(1).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"current");
    }
    #[cfg(unix)]
    #[test]
    fn symlink_ancestor_is_blocked() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let st = StepStore::new(state.path(), root.path(), 1, 1).unwrap();
        std::os::unix::fs::symlink(state.path(), root.path().join("link")).unwrap();
        assert!(st.before(1, Path::new("link/missing")).is_err());
    }
}
