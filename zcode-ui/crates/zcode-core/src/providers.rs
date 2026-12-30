use crate::state::now;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiFormat {
    #[default]
    OpenAiChat,
    AnthropicMessages,
    OpenAiResponses,
}

impl ApiFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiResponses => "openai-responses",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PoolPolicy {
    #[default]
    Smart,
    RoundRobin,
    Ordered,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KeySlot {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub paused_until: u64,
    #[serde(default)]
    pub last_status: u16,
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub failures: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicKeySlot {
    pub id: String,
    pub label: String,
    pub api_key_hint: String,
    pub enabled: bool,
    pub paused: bool,
    pub paused_until: u64,
    pub last_status: u16,
    pub latency_ms: u64,
    pub requests: u64,
    pub failures: u64,
}

fn mask_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.chars().count() <= 6 {
        "••••".into()
    } else {
        let tail: String = trimmed
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("••••{tail}")
    }
}

impl KeySlot {
    pub fn is_paused(&self) -> bool {
        self.paused_until > now()
    }

    pub fn to_public(&self) -> PublicKeySlot {
        PublicKeySlot {
            id: self.id.clone(),
            label: self.label.clone(),
            api_key_hint: mask_key(&self.api_key),
            enabled: self.enabled,
            paused: self.is_paused(),
            paused_until: self.paused_until,
            last_status: self.last_status,
            latency_ms: self.latency_ms,
            requests: self.requests,
            failures: self.failures,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub format: ApiFormat,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub pool_policy: PoolPolicy,
    #[serde(default)]
    pub key_pool: Vec<KeySlot>,
    #[serde(default)]
    pub rr_cursor: usize,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicProviderProfile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub format: ApiFormat,
    pub has_api_key: bool,
    pub api_key_hint: String,
    pub models: Vec<String>,
    pub enabled: bool,
    pub pool_policy: PoolPolicy,
    pub key_pool: Vec<PublicKeySlot>,
}

impl ProviderProfile {
    pub fn to_public(&self) -> PublicProviderProfile {
        let has_pool_key = self
            .key_pool
            .iter()
            .any(|s| s.enabled && !s.api_key.trim().is_empty());
        let hint = if !self.api_key.trim().is_empty() {
            mask_key(&self.api_key)
        } else {
            self.key_pool
                .iter()
                .find(|s| s.enabled && !s.api_key.trim().is_empty())
                .map_or_else(String::new, |s| mask_key(&s.api_key))
        };
        PublicProviderProfile {
            id: self.id.clone(),
            name: self.name.clone(),
            base_url: self.base_url.clone(),
            format: self.format,
            has_api_key: !self.api_key.trim().is_empty() || has_pool_key,
            api_key_hint: hint,
            models: self.models.clone(),
            enabled: self.enabled,
            pool_policy: self.pool_policy,
            key_pool: self.key_pool.iter().map(KeySlot::to_public).collect(),
        }
    }

    /// Returns candidate `(Option<slot_id>, api_key)` pairs ordered by the provider's Smart Pool policy.
    pub fn candidate_keys(&self) -> Vec<(Option<String>, String)> {
        let ts = now();
        let mut eligible: Vec<&KeySlot> = self
            .key_pool
            .iter()
            .filter(|s| s.enabled && !s.api_key.trim().is_empty() && s.paused_until <= ts)
            .collect();

        // A configured pool must never bypass disabled or cooling-down slots.
        if eligible.is_empty() && !self.key_pool.is_empty() { return Vec::new(); }

        if !eligible.is_empty() {
            match self.pool_policy {
                PoolPolicy::Smart => {
                    // Prioritize lowest failure count, then healthy (2xx or untested), then lowest latency
                    eligible.sort_by_key(|s| {
                        let unhealthy = u8::from(s.last_status >= 400);
                        let lat = if s.latency_ms == 0 {
                            500
                        } else {
                            s.latency_ms
                        };
                        (unhealthy, s.failures, lat)
                    });
                }
                PoolPolicy::RoundRobin => {
                    let len = eligible.len();
                    let shift = self.rr_cursor % len;
                    eligible.rotate_left(shift);
                }
                PoolPolicy::Ordered => {}
            }
            return eligible
                .into_iter()
                .map(|s| (Some(s.id.clone()), s.api_key.clone()))
                .collect();
        }

        vec![(None, self.api_key.clone())]
    }

    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("Invalid provider id".into());
        }
        if self.name.trim().is_empty() || self.name.chars().count() > 96 {
            return Err("Invalid provider name".into());
        }
        let url = self.base_url.trim();
        if !url.is_empty()
            && (!(url.starts_with("https://") || url.starts_with("http://"))
                || url.contains('?')
                || url.contains('#')
                || url.contains('@')
                || url.chars().any(char::is_whitespace))
        {
            return Err("Base URL must be a clean http(s) URL without credentials/query".into());
        }
        if self.models.len() > 200 {
            return Err("Too many models".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProviderRegistry {
    #[serde(default)]
    pub default_provider: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub providers: Vec<ProviderProfile>,
    #[serde(default)]
    pub model_priorities: std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustomProject {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CustomProjectRegistry {
    #[serde(default)]
    pub projects: Vec<CustomProject>,
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let mut opts = fs::File::options();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub struct ProviderStore {
    path: PathBuf,
    data: ProviderRegistry,
}

impl ProviderStore {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join("providers.json");
        let data = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => ProviderRegistry::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { path, data })
    }


    pub fn set_model_priorities(
        &mut self,
        priorities: std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<(), String> {
        self.data.model_priorities = priorities;
        self.save().map_err(|e| e.to_string())
    }

    pub fn registry(&self) -> &ProviderRegistry {
        &self.data
    }

    /// Updates in-memory provider profiles without overwriting `providers.json` on disk.
    pub fn sync_in_memory(&mut self, mut profiles: Vec<ProviderProfile>) {
        for p in &mut profiles {
            if let Some(old)=self.data.providers.iter().find(|old|old.id==p.id) {
                p.rr_cursor=old.rr_cursor;
                for slot in &mut p.key_pool {
                    if let Some(prev)=old.key_pool.iter().find(|s|s.api_key==slot.api_key){
                        slot.paused_until=prev.paused_until.max(slot.paused_until);
                        slot.last_status=prev.last_status;
                        slot.failures=prev.failures;
                        slot.latency_ms=prev.latency_ms;
                        slot.requests=prev.requests;
                    }
                }
            }
        }
        if let Some(first) = profiles.first() {
            if self.data.default_provider.is_empty()
                || !profiles.iter().any(|p| p.id == self.data.default_provider)
            {
                self.data.default_provider = first.id.clone();
            }
            if self.data.default_model.is_empty()
                || !profiles
                    .iter()
                    .any(|p| p.models.iter().any(|m| m == &self.data.default_model))
            {
                self.data.default_model = first.models.first().cloned().unwrap_or_default();
            }
        }
        self.data.providers = profiles;
    }

    pub fn public_list(&self) -> Vec<PublicProviderProfile> {
        self.data
            .providers
            .iter()
            .map(ProviderProfile::to_public)
            .collect()
    }

    pub fn find(&self, id: &str) -> Option<&ProviderProfile> {
        self.data.providers.iter().find(|p| p.id == id)
    }

    pub fn resolve_for_run(
        &self,
        provider_hint: &str,
        model_hint: &str,
    ) -> Option<(ProviderProfile, String)> {
        let provider = if !provider_hint.trim().is_empty() {
            self.data
                .providers
                .iter()
                .find(|p| p.enabled && (p.id == provider_hint || p.name == provider_hint))
        } else if !self.data.default_provider.is_empty() {
            self.data
                .providers
                .iter()
                .find(|p| p.enabled && p.id == self.data.default_provider)
        } else {
            self.data.providers.iter().find(|p| p.enabled)
        }?;

        let model = if !model_hint.trim().is_empty() {
            model_hint.trim().to_string()
        } else if !self.data.default_model.is_empty() {
            self.data.default_model.clone()
        } else {
            provider.models.first()?.clone()
        };
        Some((provider.clone(), model))
    }

    pub fn upsert(&mut self, mut profile: ProviderProfile) -> Result<(), String> {
        profile.id = profile.id.trim().to_string();
        profile.name = profile.name.trim().to_string();
        profile.base_url = profile.base_url.trim().trim_end_matches('/').to_string();
        profile.validate()?;

        if let Some(existing) = self.data.providers.iter_mut().find(|p| p.id == profile.id) {
            if profile.api_key.trim().is_empty() && !existing.api_key.is_empty() {
                profile.api_key = existing.api_key.clone();
            }
            if profile.key_pool.is_empty() && !existing.key_pool.is_empty() {
                profile.key_pool = existing.key_pool.clone();
                profile.pool_policy = existing.pool_policy;
                profile.rr_cursor = existing.rr_cursor;
            }
            *existing = profile;
        } else {
            // Seed primary key into the Smart Pool automatically if provided
            if !profile.api_key.trim().is_empty() && profile.key_pool.is_empty() {
                profile.key_pool.push(KeySlot {
                    id: "slot-1".into(),
                    label: "Основной ключ".into(),
                    api_key: profile.api_key.clone(),
                    enabled: true,
                    paused_until: 0,
                    last_status: 0,
                    latency_ms: 0,
                    requests: 0,
                    failures: 0,
                });
            }
            self.data.providers.push(profile);
        }
        self.save().map_err(|e| e.to_string())
    }

    pub fn add_slot(
        &mut self,
        provider_id: &str,
        label: String,
        api_key: String,
    ) -> Result<PublicKeySlot, String> {
        let key = api_key.trim().to_string();
        if key.is_empty() {
            return Err("API key is required".into());
        }
        let prov = self
            .data
            .providers
            .iter_mut()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| "Provider not found".to_string())?;
        let next_num = prov.key_pool.len() + 1;
        let id = format!("slot-{}-{}", next_num, now() % 10000);
        let lbl = if label.trim().is_empty() {
            format!("Ключ #{next_num}")
        } else {
            label.trim().chars().take(48).collect()
        };
        let slot = KeySlot {
            id,
            label: lbl,
            api_key: key,
            enabled: true,
            paused_until: 0,
            last_status: 0,
            latency_ms: 0,
            requests: 0,
            failures: 0,
        };
        let pub_slot = slot.to_public();
        prov.key_pool.push(slot);
        self.save().map_err(|e| e.to_string())?;
        Ok(pub_slot)
    }

    pub fn remove_slot(&mut self, provider_id: &str, slot_id: &str) -> Result<bool, String> {
        let prov = self
            .data
            .providers
            .iter_mut()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| "Provider not found".to_string())?;
        let before = prov.key_pool.len();
        prov.key_pool.retain(|s| s.id != slot_id);
        let changed = prov.key_pool.len() != before;
        if changed {
            self.save().map_err(|e| e.to_string())?;
        }
        Ok(changed)
    }

    pub fn toggle_slot(
        &mut self,
        provider_id: &str,
        slot_id: &str,
        enabled: Option<bool>,
        pause_secs: Option<u64>,
    ) -> Result<(), String> {
        let prov = self
            .data
            .providers
            .iter_mut()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| "Provider not found".to_string())?;
        let slot = prov
            .key_pool
            .iter_mut()
            .find(|s| s.id == slot_id)
            .ok_or_else(|| "Slot not found".to_string())?;
        if let Some(en) = enabled {
            slot.enabled = en;
        }
        if let Some(secs) = pause_secs {
            slot.paused_until = if secs == 0 { 0 } else { now().saturating_add(secs) };
        }
        self.save().map_err(|e| e.to_string())
    }

    pub fn set_pool_policy(&mut self, provider_id: &str, policy: PoolPolicy) -> Result<(), String> {
        let prov = self
            .data
            .providers
            .iter_mut()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| "Provider not found".to_string())?;
        prov.pool_policy = policy;
        self.save().map_err(|e| e.to_string())
    }

    pub fn reset_pauses(&mut self, provider_id: &str) -> Result<(), String> {
        let prov = self
            .data
            .providers
            .iter_mut()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| "Provider not found".to_string())?;
        for slot in &mut prov.key_pool {
            slot.paused_until = 0;
            slot.failures = 0;
        }
        self.save().map_err(|e| e.to_string())
    }

    pub fn record_slot_result(
        &mut self,
        provider_id: &str,
        slot_id: &str,
        ok: bool,
        status: u16,
        latency_ms: u64,
    ) {
        if let Some(prov) = self.data.providers.iter_mut().find(|p| p.id == provider_id) {
            prov.rr_cursor = prov.rr_cursor.wrapping_add(1);
            if let Some(slot) = prov.key_pool.iter_mut().find(|s| s.id == slot_id) {
                slot.requests = slot.requests.saturating_add(1);
                slot.last_status = status;
                slot.latency_ms = latency_ms;
                if ok {
                    slot.failures = 0;
                    slot.paused_until = 0;
                } else {
                    slot.failures = slot.failures.saturating_add(1);
                    if status == 429 || status >= 500 || status == 401 || status == 403 {
                        slot.paused_until = now() + 120;
                    }
                }
            }
                // Runtime metrics must not overwrite the web provider catalogue.
        }
    }

    pub fn cool_down(&mut self, provider_id:&str, key:&str, seconds:u64) {
        if let Some(p)=self.data.providers.iter_mut().find(|p|p.id==provider_id) {
            let until=now().saturating_add(seconds);
            for slot in p.key_pool.iter_mut().filter(|s|s.api_key.trim()==key.trim()) {
                slot.paused_until=until;
            }
        }
    }

    pub fn remove(&mut self, id: &str) -> Result<bool, String> {
        let before = self.data.providers.len();
        self.data.providers.retain(|p| p.id != id);
        if self.data.default_provider == id {
            self.data.default_provider.clear();
        }
        let changed = self.data.providers.len() != before;
        if changed {
            self.save().map_err(|e| e.to_string())?;
        }
        Ok(changed)
    }

    pub fn set_defaults(&mut self, provider: String, model: String) -> Result<(), String> {
        self.data.default_provider = provider.trim().to_string();
        self.data.default_model = model.trim().to_string();
        self.save().map_err(|e| e.to_string())
    }

    fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.data).map_err(io::Error::other)?;
        write_secret_file(&self.path, &bytes)
    }
}

pub struct ProjectStore {
    path: PathBuf,
    data: CustomProjectRegistry,
}

impl ProjectStore {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join("projects.json");
        let data = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => CustomProjectRegistry::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { path, data })
    }

    pub fn list(&self) -> &[CustomProject] {
        &self.data.projects
    }

    pub fn find(&self, id: &str) -> Option<&CustomProject> {
        self.data.projects.iter().find(|p| p.id == id)
    }

    pub fn upsert(
        &mut self,
        id: String,
        name: String,
        root: PathBuf,
    ) -> Result<CustomProject, String> {
        let id = id.trim().to_string();
        let name = name.trim().to_string();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("Invalid project id".into());
        }
        if name.is_empty() || name.chars().count() > 96 {
            return Err("Invalid project name".into());
        }
        let canonical = root
            .canonicalize()
            .map_err(|e| format!("Directory does not exist: {e}"))?;
        if !canonical.is_dir() {
            return Err("Project root must be a directory".into());
        }
        let item = CustomProject {
            id: id.clone(),
            name,
            root: canonical,
        };
        if let Some(existing) = self.data.projects.iter_mut().find(|p| p.id == id) {
            *existing = item.clone();
        } else {
            self.data.projects.push(item.clone());
        }
        let bytes = serde_json::to_vec_pretty(&self.data).map_err(|e| e.to_string())?;
        write_secret_file(&self.path, &bytes).map_err(|e| e.to_string())?;
        Ok(item)
    }

    pub fn remove(&mut self, id: &str) -> Result<bool, String> {
        let before = self.data.projects.len();
        self.data.projects.retain(|p| p.id != id);
        let changed = self.data.projects.len() != before;
        if changed {
            let bytes = serde_json::to_vec_pretty(&self.data).map_err(|e| e.to_string())?;
            write_secret_file(&self.path, &bytes).map_err(|e| e.to_string())?;
        }
        Ok(changed)
    }
}
