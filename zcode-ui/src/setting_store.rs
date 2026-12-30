use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};

pub struct SettingStore {
    settings_path: PathBuf,
    instructions_path: PathBuf,
    inner: Mutex<Map<String, Value>>,
}

impl SettingStore {
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let home = resolve_home_dir(state_dir);
        let instructions_path = home.join(".zcode").join("AGENTS.md");
        Self::open_with_instructions_path(state_dir, instructions_path)
    }

    pub fn open_with_instructions_path(
        state_dir: &Path,
        instructions_path: PathBuf,
    ) -> io::Result<Self> {
        fs::create_dir_all(state_dir)?;
        let settings_path = state_dir.join("settings.json");
        let mut map = if settings_path.is_file() {
            let raw = fs::read_to_string(&settings_path)?;
            match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(obj)) => obj,
                _ => Map::new(),
            }
        } else {
            Map::new()
        };
        let mutated = ensure_required_defaults(&mut map);
        if mutated || !settings_path.is_file() {
            atomic_write_json(&settings_path, &Value::Object(map.clone()))?;
        }
        Ok(Self {
            settings_path,
            instructions_path,
            inner: Mutex::new(map),
        })
    }

    pub fn get(&self) -> Value {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Value::Object(guard.clone())
    }

    pub fn update(&self, patch: &Value) -> Result<Value, String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(obj) = patch.as_object() {
            merge_json_objects(&mut guard, obj);
        }
        ensure_required_defaults(&mut guard);
        let snapshot = Value::Object(guard.clone());
        atomic_write_json(&self.settings_path, &snapshot)
            .map_err(|e| format!("failed to persist settings.json: {e}"))?;
        Ok(snapshot)
    }

    pub fn set_key(&self, key: &str, val: Value) -> Result<Value, String> {
        let mut patch = Map::new();
        patch.insert(key.to_string(), val);
        self.update(&Value::Object(patch))
    }

    pub fn get_user_instructions(&self) -> Result<Value, String> {
        let content = match fs::read_to_string(&self.instructions_path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                return Err(format!(
                    "failed to read {}: {err}",
                    self.instructions_path.display()
                ));
            }
        };
        Ok(json!({
            "content": content,
            "filePath": path_to_string(&self.instructions_path),
        }))
    }

    pub fn save_user_instructions(&self, content: &str) -> Result<Value, String> {
        if let Some(parent) = self.instructions_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        atomic_write_bytes(&self.instructions_path, content.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", self.instructions_path.display()))?;
        Ok(json!({
            "filePath": path_to_string(&self.instructions_path),
        }))
    }

    /// Dispatches RPC methods on the `setting` channel.
    /// Returns `(response_payload, did_change_settings)`.
    pub fn dispatch(&self, method: &str, args: &Value) -> Result<(Value, bool), String> {
        match method {
            "get" | "getAll" | "read" | "all" => Ok((self.get(), false)),
            "update" => {
                let patch = first_arg(args);
                self.update(patch)?;
                Ok((Value::Null, true))
            }
            "set" => {
                if let Some(arr) = args.as_array()
                    && arr.len() >= 2
                    && let Some(key) = arr[0].as_str()
                {
                    self.set_key(key, arr[1].clone())?;
                    return Ok((Value::Null, true));
                }
                let arg0 = first_arg(args);
                if let Some(obj) = arg0.as_object() {
                    if let (Some(key), Some(val)) =
                        (obj.get("key").and_then(Value::as_str), obj.get("value"))
                    {
                        self.set_key(key, val.clone())?;
                    } else {
                        self.update(arg0)?;
                    }
                    return Ok((Value::Null, true));
                }
                Ok((Value::Null, false))
            }
            "getUserInstructions" => Ok((self.get_user_instructions()?, false)),
            "saveUserInstructions" => {
                let arg0 = first_arg(args);
                let content = arg0
                    .as_str()
                    .or_else(|| arg0.get("content").and_then(Value::as_str))
                    .unwrap_or("");
                let res = self.save_user_instructions(content)?;
                Ok((res, true))
            }
            _ => Ok((Value::Null, false)),
        }
    }
}

fn ensure_required_defaults(map: &mut Map<String, Value>) -> bool {
    let mut changed = false;

    let domain_invalid = map
        .get("providerFamilyDomain")
        .and_then(Value::as_str)
        .map(str::is_empty)
        .unwrap_or(true);
    if domain_invalid {
        map.insert(
            "providerFamilyDomain".to_string(),
            Value::String("zai".to_string()),
        );
        changed = true;
    }

    if map.get("providerFamilyDomainMigrated") != Some(&Value::Bool(true)) {
        map.insert("providerFamilyDomainMigrated".to_string(), Value::Bool(true));
        changed = true;
    }

    let locale_invalid = map
        .get("locale")
        .and_then(Value::as_str)
        .map(str::is_empty)
        .unwrap_or(true);
    if locale_invalid {
        map.insert("locale".to_string(), Value::String("en-US".to_string()));
        changed = true;
    }

    changed
}

fn merge_json_objects(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (k, v) in patch {
        match (target.get_mut(k), v) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                merge_json_objects(existing, incoming);
            }
            (_, Value::Null) => {
                target.remove(k);
            }
            _ => {
                target.insert(k.clone(), v.clone());
            }
        }
    }
}

fn first_arg(args: &Value) -> &Value {
    match args.as_array() {
        Some(arr) => arr.first().unwrap_or(&Value::Null),
        None => args,
    }
}

fn resolve_home_dir(fallback_base: &Path) -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback_base.to_path_buf())
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn atomic_write_json(path: &Path, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    atomic_write_bytes(path, &bytes)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data");
    let tmp_path = path.with_file_name(format!(".{file_name}.{}.{nanos}.tmp", std::process::id()));
    fs::write(&tmp_path, bytes)?;
    fs::rename(&tmp_path, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_login_bypass_defaults_and_persists_updates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agents_md = dir.path().join("home/.zcode/AGENTS.md");
        let store =
            SettingStore::open_with_instructions_path(dir.path(), agents_md.clone()).expect("open");

        let initial = store.get();
        assert_eq!(initial["providerFamilyDomain"], "zai");
        assert_eq!(initial["providerFamilyDomainMigrated"], true);
        assert_eq!(initial["locale"], "en-US");

        let (_, changed) = store
            .dispatch(
                "update",
                &json!([{
                    "locale": "ru-RU",
                    "theme": "dark",
                    "providerFamilyDomainMigrated": null
                }]),
            )
            .expect("update");
        assert!(changed);

        // Reload from disk to verify persistence and invariant restoration.
        let reloaded =
            SettingStore::open_with_instructions_path(dir.path(), agents_md).expect("reload");
        let data = reloaded.get();
        assert_eq!(data["locale"], "ru-RU");
        assert_eq!(data["theme"], "dark");
        assert_eq!(data["providerFamilyDomain"], "zai");
        assert_eq!(data["providerFamilyDomainMigrated"], true);
    }

    #[test]
    fn reads_and_saves_user_instructions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agents_md = dir.path().join("custom_home/.zcode/AGENTS.md");
        let store =
            SettingStore::open_with_instructions_path(dir.path(), agents_md.clone()).expect("open");

        let (empty, _) = store
            .dispatch("getUserInstructions", &Value::Null)
            .expect("read empty");
        assert_eq!(empty["content"], "");

        let (saved, changed) = store
            .dispatch("saveUserInstructions", &json!(["Always run cargo test."]))
            .expect("save");
        assert!(changed);
        assert!(saved["filePath"].as_str().unwrap_or("").ends_with("AGENTS.md"));

        let (loaded, _) = store
            .dispatch("getUserInstructions", &Value::Null)
            .expect("read saved");
        assert_eq!(loaded["content"], "Always run cargo test.");
    }
}
