//! Ordered task-group projection. One writer, independent of task contents.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "type", content = "key", rename_all = "lowercase")]
enum Node {
    Group(String),
    Task(String),
}

#[derive(Serialize, Deserialize, Default)]
struct Admission {
    host: String,
    organized: bool,
    receipt: Option<String>,
    deleted: bool,
    system: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Groups {
    groups: BTreeMap<String, Value>,
    root: VecDeque<Node>,
    children: BTreeMap<String, VecDeque<Node>>,
    admissions: BTreeMap<String, Admission>,
    sequence: u64,
}

fn field<'a>(input: &'a Value, name: &str) -> Result<&'a str, String> {
    input[name]
        .as_str()
        .filter(|v| !v.trim().is_empty() && v.len() <= 8192)
        .ok_or_else(|| format!("task-group.invalid-{name}"))
}

fn key(task: &Value) -> Result<String, String> {
    let path = field(task, "workspacePath")?;
    let workspace = task["workspaceIdentity"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(path);
    if workspace.len() > 8192 {
        return Err("task-group.invalid-workspace".into());
    }
    Ok(json!([workspace, field(task, "taskId")?]).to_string())
}

fn parent(input: &Value, name: &str) -> Result<Option<String>, String> {
    if input.get(name) == Some(&Value::Null) {
        Ok(None)
    } else {
        Ok(Some(field(input, name)?.into()))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Groups {
    fn read(&self) -> Result<Value, String> {
        let mut members = vec![];
        for (group_id, nodes) in &self.children {
            for (position, node) in nodes.iter().enumerate() {
                let Node::Task(key) = node else {
                    return Err("task-group.invalid-member".into());
                };
                let (workspace, task): (String, String) =
                    serde_json::from_str(key).map_err(|e| e.to_string())?;
                members.push(json!({"groupId":group_id,"workspaceKey":workspace,"taskId":task,"sortOrder":position}));
            }
        }
        let order: Vec<_> = self
            .root
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let mut item = json!(node);
                item["sortOrder"] = json!(i);
                item
            })
            .collect();
        Ok(
            json!({"groups":self.groups.values().collect::<Vec<_>>(),"members":members,"order":order}),
        )
    }
    fn save(&mut self, input: &Value) -> Result<Value, String> {
        if !input.is_object() {
            return Err("task-group.invalid-input".into());
        }
        let ts = now_ms();
        let id = if input.get("id").is_some() {
            let id = field(input, "id")?.to_owned();
            if !self.groups.contains_key(&id) {
                return Err("task-group.not-found".into());
            }
            id
        } else {
            self.sequence += 1;
            let id = format!("group-{ts}-{}", self.sequence);
            self.root.push_front(Node::Group(id.clone()));
            self.groups.insert(
                id.clone(),
                json!({"id":id,"createdAt":ts,"title":"New group","color":"gray"}),
            );
            self.children.insert(id.clone(), VecDeque::new());
            id
        };
        let group = self.groups.get_mut(&id).ok_or("task-group.not-found")?;
        if input.get("title").is_some() {
            let title = field(input, "title")?.trim();
            if title.encode_utf16().count() > 200 {
                return Err("task-group.invalid-title".into());
            }
            group["title"] = json!(title);
        }
        if input.get("color").is_some() {
            let color = field(input, "color")?;
            if !matches!(
                color,
                "gray" | "red" | "orange" | "yellow" | "green" | "blue" | "purple"
            ) {
                return Err("task-group.invalid-color".into());
            }
            group["color"] = json!(color);
        }
        group["updatedAt"] = json!(ts);
        Ok(group.clone())
    }
    fn ungroup(&mut self, id: &str) -> Result<Value, String> {
        if self.groups.remove(id).is_none() {
            return Ok(Value::Null);
        }
        let pos = self
            .root
            .iter()
            .position(|v| v == &Node::Group(id.into()))
            .ok_or("task-group.invalid-order")?;
        self.root.remove(pos);
        let mut tail = self.root.split_off(pos);
        for node in self.children.remove(id).unwrap_or_default() {
            if let Node::Task(key) = &node {
                self.admissions
                    .get_mut(key)
                    .ok_or("task-group.unknown-task")?
                    .organized = true;
            }
            self.root.push_back(node);
        }
        self.root.append(&mut tail);
        Ok(Value::Null)
    }
    fn node(&self, input: &Value) -> Result<Node, String> {
        match field(input, "type")? {
            "group" => Ok(Node::Group(field(input, "groupId")?.to_string())),
            "task" => {
                let task = &input["task"];
                let k = key(task)?;
                let a = self.admissions.get(&k).ok_or("task-group.unknown-task")?;
                if a.host != field(task, "hostId")? || a.deleted {
                    return Err("task-group.invalid-task".into());
                }
                Ok(Node::Task(k))
            }
            _ => Err("task-group.invalid-node".into()),
        }
    }
    fn children_mut(&mut self, group: Option<&str>) -> Result<&mut VecDeque<Node>, String> {
        match group {
            Some(id) => self
                .children
                .get_mut(id)
                .ok_or_else(|| "task-group.not-found".into()),
            None => Ok(&mut self.root),
        }
    }
    fn move_node(&mut self, input: &Value) -> Result<Value, String> {
        let node = self.node(&input["node"])?;
        let from = parent(input, "sourceGroupId")?;
        let to = parent(input, "groupId")?;
        if matches!(node, Node::Group(_)) && (from.is_some() || to.is_some()) {
            return Err("task-group.invalid-group".into());
        }
        let source = self.children_mut(from.as_deref())?;
        let i = source
            .iter()
            .position(|n| n == &node)
            .ok_or("task-group.stale-source")?;
        source.remove(i);
        let at = if let Some(anchor) = input.get("anchor") {
            let target = self.node(&anchor["node"])?;
            let side = field(anchor, "side")?;
            if !matches!(side, "before" | "after") {
                return Err("task-group.invalid-side".into());
            }
            self.children_mut(to.as_deref())?
                .iter()
                .position(|n| n == &target)
                .ok_or("task-group.stale-anchor")?
                + usize::from(side == "after")
        } else {
            0
        };
        if let Node::Task(k) = &node {
            self.admissions
                .get_mut(k)
                .ok_or("task-group.unknown-task")?
                .organized = true;
        }
        self.children_mut(to.as_deref())?.insert(at, node);
        Ok(Value::Null)
    }
    fn detach(&mut self, node: &Node) {
        self.root.retain(|n| n != node);
        for items in self.children.values_mut() {
            items.retain(|n| n != node)
        }
    }
    fn admit(&mut self, input: &Value) -> Result<Value, String> {
        let tasks = input["tasks"]
            .as_array()
            .filter(|t| t.len() <= 10000)
            .ok_or("task-group.invalid-tasks")?;
        let placement = input.get("placement");
        let place_key = placement.map(|p| key(&p["task"])).transpose()?;
        let mut found = false;
        for task in tasks {
            let k = key(task)?;
            let host = field(task, "hostId")?;
            let node = Node::Task(k.clone());
            let admission = self.admissions.entry(k.clone()).or_insert_with(|| {
                self.root.push_front(node.clone());
                Admission {
                    host: host.to_string(),
                    ..Admission::default()
                }
            });
            if host != admission.host {
                return Err("task-group.invalid-host".into());
            }
            if task["deleted"] == true {
                admission.deleted = true;
                self.detach(&node);
                continue;
            }
            if admission.deleted {
                continue;
            }
            if let Some(p) = placement.filter(|_| place_key.as_deref() == Some(k.as_str())) {
                found = true;
                if field(&p["task"], "hostId")? != host {
                    return Err("task-group.invalid-host".into());
                }
                let receipt = field(p, "creationId")?;
                if admission.receipt.is_none() {
                    admission.receipt = Some(receipt.into());
                    if !admission.organized {
                        admission.organized = true;
                        let group = parent(p, "groupId")?.filter(|g| self.groups.contains_key(g));
                        self.detach(&node);
                        self.children_mut(group.as_deref())?.push_front(node);
                    }
                }
                continue;
            }
            let kind = if task["cronAutomationId"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            {
                Some(("cron", "blue"))
            } else if task["offPeakTaskId"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            {
                Some(("off-peak", "purple"))
            } else {
                None
            };
            if let Some((kind, color)) = kind
                && !admission.system
            {
                admission.system = true;
                if !admission.organized && task["archived"] != true {
                    let id = format!("zcode-default-group-{kind}");
                    if !self.groups.contains_key(&id) {
                        let ts = now_ms();
                        self.groups.insert(id.clone(),json!({"id":id,"title":kind,"color":color,"createdAt":ts,"updatedAt":ts}));
                        self.root.push_front(Node::Group(id.clone()));
                    }
                    self.detach(&node);
                    self.children.entry(id).or_default().push_front(node);
                }
            }
        }
        if placement.is_some() && !found {
            return Err("task-group.invalid-placement".into());
        }
        Ok(Value::Null)
    }
}

/// A task reference is a lookup key, never proof that a task exists. Resolve
/// authoritative Host facts before reading or mutating organizational state.
pub fn dispatch_checked(
    state_dir: &Path,
    method: &str,
    args: &[Value],
    read_tasks: impl FnOnce() -> Value,
) -> Result<Value, String> {
    if !matches!(method, "move" | "admit") {
        return dispatch(state_dir, method, args);
    }
    let view = read_tasks();
    let mut verified = BTreeMap::new();
    for task in view.as_array().ok_or("task-group.task-unavailable")? {
        if let Ok(k) = key(task) {
            verified.insert(k, task);
        }
    }
    let resolve = |task: &Value| -> Result<&Value, String> {
        let fact = verified
            .get(&key(task)?)
            .copied()
            .ok_or("task-group.task-unavailable")?;
        if fact["hostId"] != task["hostId"] || fact["workspacePath"] != task["workspacePath"] {
            return Err("task-group.host-identity-mismatch".into());
        }
        Ok(fact)
    };
    let mut input = args.first().cloned().ok_or("task-group.missing-input")?;
    if method == "move" {
        for node in [&input["node"], &input["anchor"]["node"]] {
            if node["type"] == "task" {
                let fact = resolve(&node["task"])?;
                if fact["archived"] == true || fact["deleted"] == true {
                    return Err("task-group.task-unavailable".into());
                }
            }
        }
    } else {
        let refs = input["tasks"]
            .as_array()
            .filter(|t| t.len() <= 10000)
            .ok_or("task-group.invalid-tasks")?;
        // Offline workspaces must retain old members. An unresolved reference
        // does not imply deletion, and cannot be used to place a new task.
        let mut tasks: Vec<_> = refs
            .iter()
            .filter_map(|task| resolve(task).ok())
            .cloned()
            .collect();
        tasks.sort_by_key(|task| task["createdAt"].as_u64().unwrap_or_default());
        if let Some(placement) = input.get("placement") {
            let fact = resolve(&placement["task"])?;
            if fact["deleted"] == true {
                return Err("task-group.created-task-unavailable".into());
            }
        }
        input["tasks"] = Value::Array(tasks);
    }
    dispatch(state_dir, method, &[input])
}

pub fn dispatch(state_dir: &Path, method: &str, args: &[Value]) -> Result<Value, String> {
    fs::create_dir_all(state_dir).map_err(|e| e.to_string())?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state_dir.join("task-groups.lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let path = state_dir.join("task-groups.json");
    let previous = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    let mut groups: Groups = match &previous {
        None => Groups::default(),
        Some(bytes) => {
            serde_json::from_slice(bytes).map_err(|e| format!("task-group.invalid-store: {e}"))?
        }
    };
    let input = args.first().unwrap_or(&Value::Null);
    let response = match method {
        "read" => return groups.read(),
        "list" | "getAll" => return Ok(json!(groups.groups.values().collect::<Vec<_>>())),
        "save" => groups.save(input)?,
        "move" => groups.move_node(input)?,
        "ungroup" => groups.ungroup(input.as_str().ok_or("task-group.invalid-id")?)?,
        "admit" => groups.admit(input)?,
        _ => return Err("task-group.unknown-method".into()),
    };
    let bytes = serde_json::to_vec(&groups).map_err(|e| e.to_string())?;
    if previous.as_deref() != Some(&bytes) {
        let tmp = state_dir.join(format!(
            "task-groups.{}.{}.tmp",
            std::process::id(),
            now_ms()
        ));
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        let result = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        if let Err(e) = result.and_then(|_| fs::rename(&tmp, path)) {
            let _ = fs::remove_file(tmp);
            return Err(e.to_string());
        }
    }
    Ok(response)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_members_placement_replay_and_stale_move() {
        let dir = tempfile::tempdir().unwrap();
        let rpc = |method: &str, input: Value| dispatch(dir.path(), method, &[input]);
        let group = rpc("save", json!({"title":"Features","color":"green"})).unwrap();
        let id = &group["id"];
        let a = json!({"hostId":"local","workspacePath":"a","workspaceIdentity":" canonical ","taskId":"17"});
        let b = json!({"hostId":"local","workspacePath":"b","taskId":"17"});
        let admit = json!({"tasks":[a,b],"placement":{"task":a,"groupId":id,"creationId":"a1"}});
        rpc("admit", admit.clone()).unwrap();
        let first = rpc("read", Value::Null).unwrap();
        assert_eq!(
            first["members"],
            json!([{"groupId":id,"workspaceKey":"canonical","taskId":"17","sortOrder":0}])
        );
        let move_out = json!({"node":{"type":"task","task":a},"sourceGroupId":id,"groupId":null,"anchor":{"node":{"type":"task","task":b},"side":"after"}});
        rpc("move", move_out.clone()).unwrap();
        assert!(rpc("move", move_out).is_err());
        rpc("admit", admit).unwrap();
        let last = rpc("read", Value::Null).unwrap();
        assert_eq!(last["members"], json!([]));
        assert_eq!(last["order"][1]["key"], key(&a).unwrap());
        rpc("ungroup", id.clone()).unwrap();
        assert_eq!(rpc("read", Value::Null).unwrap()["groups"], json!([]));
    }

    #[test]
    fn stale_anchor_and_corruption_never_rewrite_store() {
        let dir = tempfile::tempdir().unwrap();
        let rpc = |method: &str, input: Value| dispatch(dir.path(), method, &[input]);
        let task = json!({"hostId":"local","workspacePath":"a","taskId":"4"});
        rpc("admit", json!({"tasks":[task]})).unwrap();
        let first = rpc("read", Value::Null).unwrap();
        assert!(rpc("move",json!({"node":{"type":"task","task":task},"sourceGroupId":null,"groupId":null,"anchor":{"node":{"type":"group","groupId":"missing"},"side":"before"}})).is_err());
        assert_eq!(rpc("read", Value::Null).unwrap(), first);
        let path = dir.path().join("task-groups.json");
        fs::write(&path, b"{").unwrap();
        assert!(rpc("save", json!({"title":"x"})).is_err());
        assert_eq!(fs::read(path).unwrap(), b"{");
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;
    #[test]
    fn host_is_authoritative() {
        let dir = tempfile::tempdir().unwrap();
        let task = json!({"hostId":"local","workspacePath":"root","taskId":"17"});
        let mut forged = task.clone();
        forged["hostId"] = json!("foreign");
        let facts = || json!([task]);
        dispatch_checked(dir.path(), "admit", &[json!({"tasks":[forged]})], facts).unwrap();
        assert_eq!(
            dispatch(dir.path(), "read", &[]).unwrap()["order"],
            json!([])
        );
        dispatch_checked(dir.path(), "admit", &[json!({"tasks":[task]})], facts).unwrap();
        assert_eq!(
            dispatch(dir.path(), "read", &[]).unwrap()["order"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let invalid =
            json!({"node":{"type":"task","task":forged},"sourceGroupId":null,"groupId":null});
        assert!(dispatch_checked(dir.path(), "move", &[invalid], facts).is_err());
    }
}
