//! Real `provider-settings` / `model-selection` backend for the original
//! `@zcode/web` UI: personal (custom) providers stored on disk, resolved with
//! the same semantics as `packages/provider/src` (v4.2.0):
//!
//! - catalog `config/provider/zcode-builtin.json` supplies provider templates
//!   and layered model rules (`modelRules` → `modelApiRules` → `providerSiteRules`
//!   → `templateModelRules` → `builtinProviderModelRules` → personal exact rule);
//! - sparse overlay merge follows `config-overlay.ts`: a missing key inherits the
//!   base, `null` overwrites, objects merge field-wise, and a discriminated
//!   `access` with a different `type` replaces the whole object;
//! - providerId / label generation mirrors `nextPersonalProviderId` and
//!   `nextPersonalProviderLabel` in `config-service.ts`;
//! - responses are full `ProviderSettingsView` / `ModelSelectionView` objects
//!   with a monotonically increasing `revision` (the UI rejects stale views).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

const API_TYPES: [&str; 5] = [
    "anthropic-messages",
    "openai-chat-completions",
    "openai-responses",
    "google-interactions",
    "google-generative-ai",
];

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

struct Template {
    template_id: String,
    name_map: Value,
    config: Value,
}

struct ModelRule {
    /// match target: modelId regex (case-insensitive)
    model_re: Option<Regex>,
    api_type: Option<String>,
    base_url_re: Option<Regex>,
    template_id: Option<String>,
    provider_id: Option<String>,
    config: Value,
}

struct Catalog {
    templates: Vec<Template>,
    account_ids: Vec<String>,
    /// rule layers in resolution order
    rules: Vec<ModelRule>,
}

fn compile_model_re(pattern: &str) -> Option<Regex> {
    Regex::new(&format!("(?i)^(?:{pattern})$")).ok()
}

fn compile_sensitive_re(pattern: &str) -> Option<Regex> {
    Regex::new(&format!("^(?:{pattern})$")).ok()
}

fn opt_str(rule: &Map<String, Value>, key: &str) -> Option<String> {
    rule.get(key).and_then(|v| v.as_str()).map(str::to_owned)
}

impl Catalog {
    fn load(path: &Path) -> std::io::Result<Catalog> {
        let raw = fs::read_to_string(path)?;
        let root: Value = serde_json::from_str(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let config = root.get("config").cloned().unwrap_or(json!({}));
        let provider_rules = config
            .get("providerConfigRules")
            .cloned()
            .unwrap_or(json!({}));
        let model_rules = config.get("modelConfigRules").cloned().unwrap_or(json!({}));

        let templates = provider_rules
            .get("templateRules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|t| {
                let t = t.as_object()?;
                Some(Template {
                    template_id: opt_str(t, "templateId")?,
                    name_map: t.get("templateNameMap").cloned().unwrap_or(json!({})),
                    config: t.get("config").cloned().unwrap_or(json!({})),
                })
            })
            .collect();

        let account_ids = provider_rules
            .get("providerRules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|p| p.get("providerId").and_then(Value::as_str).map(str::to_owned))
            .collect();

        let mut rules: Vec<ModelRule> = Vec::new();
        let mut push_layer = |key: &str, kind: u8| {
            let arr = model_rules
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in arr {
                let Some(rule) = item.as_object() else { continue };
                let model_re = opt_str(rule, "modelMatch").as_deref().and_then(compile_model_re);
                if key == "modelRules"
                    || key == "modelApiRules"
                    || key == "providerSiteRules"
                    || key == "templateModelRules"
                {
                    if model_re.is_none() {
                        continue;
                    }
                }
                rules.push(ModelRule {
                    model_re: (key != "builtinProviderModelRules").then(|| model_re).flatten(),
                    api_type: (kind == 1).then(|| opt_str(rule, "apiTypeMatch")).flatten(),
                    base_url_re: (kind == 2)
                        .then(|| opt_str(rule, "baseUrlMatch").as_deref().and_then(compile_sensitive_re))
                        .flatten(),
                    template_id: (kind == 3).then(|| opt_str(rule, "templateId")).flatten(),
                    provider_id: (kind == 4).then(|| opt_str(rule, "providerId")).flatten(),
                    config: rule.get("config").cloned().unwrap_or(json!({})),
                });
            }
        };
        // Resolution order per packages/provider/src/config/schema.ts.
        push_layer("modelRules", 0);
        push_layer("modelApiRules", 1);
        push_layer("providerSiteRules", 2);
        push_layer("templateModelRules", 3);
        push_layer("builtinProviderModelRules", 4);

        Ok(Catalog {
            templates,
            account_ids,
            rules,
        })
    }

    fn template(&self, id: &str) -> Option<&Template> {
        self.templates.iter().find(|t| t.template_id == id)
    }
}

// ---------------------------------------------------------------------------
// Sparse overlay merge (config-overlay.ts semantics)
// ---------------------------------------------------------------------------

fn merge_into(base: &mut Map<String, Value>, next: &Map<String, Value>) {
    for (key, value) in next {
        // access is a discriminated union: a different `type` replaces the
        // whole object (overlayProviderAccess in provider-config.ts).
        if key == "access" {
            if let (Some(b), Value::Object(n)) = (base.get(key), value) {
                let different_type = b
                    .as_object()
                    .and_then(|bo| bo.get("type"))
                    .zip(n.get("type"))
                    .map(|(bt, nt)| bt != nt)
                    .unwrap_or(true);
                if different_type {
                    base.insert(key.clone(), value.clone());
                    continue;
                }
            }
        }
        match (base.get_mut(key), value) {
            (_, Value::Null) => {
                base.insert(key.clone(), value.clone());
            }
            (Some(Value::Object(b)), Value::Object(n)) => {
                merge_into(b, n);
            }
            (Some(slot), v) => {
                // Missing base (undefined) + object next: next lands wholesale
                // (overlayConfig returns `next` when base is nullish).
                *slot = v.clone();
            }
            (None, v) => {
                base.insert(key.clone(), v.clone());
            }
        }
    }
}

fn overlay_config(base: &Value, next: &Value) -> Value {
    let mut out = match base {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    match next {
        Value::Object(n) => merge_into(&mut out, n),
        Value::Null => return Value::Null,
        _ => return next.clone(),
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Personal state
// ---------------------------------------------------------------------------

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
struct PersonalProvider {
    #[serde(rename = "providerId")]
    id: String,
    #[serde(rename = "templateId", skip_serializing_if = "Option::is_none")]
    template_id: Option<String>,
    #[serde(rename = "providerName")]
    name: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    enabled: bool,
    config: Value,
}

fn default_true() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
struct PersonalModel {
    #[serde(rename = "providerId")]
    provider_id: String,
    #[serde(rename = "modelId")]
    model_id: String,
    config: Value,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
struct State {
    revision: u64,
    providers: Vec<PersonalProvider>,
    models: Vec<PersonalModel>,
    provider_order: Vec<String>,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

pub struct ProviderStore {
    catalog: Catalog,
    inner: Mutex<State>,
    state_path: PathBuf,
    health_cache: Mutex<HashMap<(String, String), Value>>,
}

pub enum Dispatch {
    Reply(Value),
    Fail(String),
}

impl ProviderStore {
    pub fn open(workspace: &Path, state_dir: &Path) -> std::io::Result<Self> {
        let primary_cat = workspace.join(".zcode-src/config/provider/zcode-builtin.json");
        let fallback_cat = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".zcode-src/config/provider/zcode-builtin.json");
        let cat_path = if primary_cat.is_file() {
            primary_cat
        } else {
            fallback_cat
        };
        let catalog = Catalog::load(&cat_path)?;
        let state_path = state_dir.join("providers.json");
        let inner = match fs::read_to_string(&state_path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => State::default(),
        };
        Ok(ProviderStore {
            catalog,
            inner: Mutex::new(inner),
            state_path,
            health_cache: Mutex::new(HashMap::new()),
        })
    }

    fn persist(&self, state: &State) {
        if let Ok(json) = serde_json::to_string_pretty(state) {
            let _ = fs::write(&self.state_path, json);
        }
    }

    /// Route an RPC call for `provider-settings` / `model-selection`.
    /// `arg` is the positional argument array the ProxyChannel sends.
    pub fn dispatch(&self, channel: &str, method: &str, arg: &Value) -> Dispatch {
        let args = arg.as_array().cloned().unwrap_or_default();
        let result = match (channel, method) {
            ("provider-settings", m) => self.provider_settings(m, args),
            ("model-selection", m) => self.model_selection(m, args),
            _ => return Dispatch::Fail(format!("unknown channel {channel}")),
        };
        match result {
            Ok(v) => Dispatch::Reply(v),
            Err(e) => Dispatch::Fail(e),
        }
    }

    // -- provider-settings --------------------------------------------------

    fn provider_settings(&self, method: &str, args: Vec<Value>) -> Result<Value, String> {
        match method {
            "getView" | "refresh" => Ok(self.settings_view()),
            "getModelHealthSnapshot" => Ok(self.health_snapshot()),
            "createPersonalProvider" => self.create_personal_provider(args.first()),
            "savePersonalProviderOverlay" => self.save_overlay(&args),
            "deletePersonalProvider" => self.delete_provider(arg_str(&args, 0)?),
            "reorderPersonalProviders" => self.reorder_providers(&args),
            "reorderPersonalModels" => self.reorder_models(&args),
            "addPersonalModel" => self.add_model(&args),
            "renamePersonalModel" => self.rename_model(arg_str(&args, 0)?, arg_str(&args, 1)?, arg_str(&args, 2)?),
            "deletePersonalModel" => self.delete_model(arg_str(&args, 0)?, arg_str(&args, 1)?),
            "setPersonalModelEnabled" => self.set_model_enabled(&args),
            "savePersonalModelDraft" => self.save_model_draft(args.first()),
            "resolveModelConfig" => self.resolve_model_config(args.first()),
            "testModelConnectivity" => Err(
                "provider-settings.testModelConnectivity must be dispatched via async WebSocket host"
                    .to_owned(),
            ),
            _ => Err(format!("provider-settings.{method} is not implemented by zcode-rust yet")),
        }
    }

    pub fn upsert_oauth_provider_with_models(
        &self,
        provider_id: &str,
        display_name: &str,
        base_url: &str,
        api_key: &str,
        models: &[(String, String)],
    ) -> Result<(), String> {
        let _ = self.mutate(|state| {
            let provider_cfg = json!({
                "apiType": "openai",
                "access": {
                    "type": "api_key",
                    "apiKey": api_key,
                    "baseUrl": base_url,
                },
            });
            if let Some(existing) = state.providers.iter_mut().find(|p| p.id == provider_id) {
                existing.enabled = true;
                existing.name = display_name.to_owned();
                existing.config = overlay_config(&existing.config, &provider_cfg);
            } else {
                state.providers.push(PersonalProvider {
                    id: provider_id.to_owned(),
                    template_id: Some(provider_id.to_owned()),
                    name: display_name.to_owned(),
                    enabled: true,
                    config: provider_cfg,
                });
                if !state.provider_order.iter().any(|id| id == provider_id) {
                    state.provider_order.push(provider_id.to_owned());
                }
            }

            for (model_id, model_label) in models {
                if let Some(existing_m) = state
                    .models
                    .iter_mut()
                    .find(|m| m.provider_id == provider_id && m.model_id == *model_id)
                {
                    existing_m.config = overlay_config(
                        &existing_m.config,
                        &json!({ "displayName": model_label, "enabled": true }),
                    );
                } else {
                    state.models.push(PersonalModel {
                        provider_id: provider_id.to_owned(),
                        model_id: model_id.clone(),
                        config: json!({
                            "displayName": model_label,
                            "enabled": true,
                        }),
                    });
                }
            }
        })?;
        Ok(())
    }

    fn mutate(&self, f: impl FnOnce(&mut State)) -> Result<Value, String> {
        let mut guard = self.inner.lock().map_err(|_| "store poisoned")?;
        f(&mut guard);
        guard.revision += 1;
        self.persist(&guard);
        let revision = guard.revision;
        drop(guard);
        Ok(self.settings_view_at(revision))
    }

    fn create_personal_provider(&self, input: Option<&Value>) -> Result<Value, String> {
        let input = input.cloned().unwrap_or(json!({}));
        let template_id = input.get("templateId").and_then(Value::as_str).map(str::to_owned);
        let locale = input
            .get("locale")
            .and_then(Value::as_str)
            .unwrap_or("en-US")
            .to_owned();
        let mut state = self.inner.lock().map_err(|_| "store poisoned")?;

        // nextPersonalProviderId: slug of templateId (or "new-provider"),
        // de-duplicated against builtin + personal ids with -2/-3 suffixes.
        let seed = template_id
            .as_deref()
            .map(normalize_seed)
            .unwrap_or_else(|| "new-provider".to_owned());
        let mut occupied: std::collections::HashSet<String> =
            self.catalog.account_ids.iter().cloned().collect();
        occupied.extend(state.providers.iter().map(|p| p.id.clone()));
        let mut id = seed.clone();
        if occupied.contains(&id) {
            let mut suffix = 2;
            loop {
                let candidate = format!("{seed}-{suffix}");
                if !occupied.contains(&candidate) {
                    id = candidate;
                    break;
                }
                suffix += 1;
            }
        }

        // Label: providerName input, else localized template name, else seed;
        // dedupe with " 2" numbering (nextPersonalProviderLabel).
        let base_label = input
            .get("providerName")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let tid = template_id.as_deref()?;
                let tpl = self.catalog.template(tid)?;
                Some(resolve_template_name(&tpl.name_map, &tid.to_string(), &locale))
            })
            .unwrap_or_else(|| seed.clone());
        let mut taken: std::collections::HashSet<String> = state
            .providers
            .iter()
            .map(|p| p.name.to_lowercase())
            .chain(self.catalog.templates.iter().filter_map(|_| None::<String>))
            .collect();
        for pid in &self.catalog.account_ids {
            let _ = pid;
        }
        let mut label = base_label.trim().to_owned();
        if taken.contains(&label.to_lowercase()) {
            let mut suffix = 2;
            loop {
                let candidate = format!("{base_label} {suffix}");
                if !taken.contains(&candidate.to_lowercase()) {
                    label = candidate;
                    break;
                }
                suffix += 1;
            }
        }
        taken.insert(label.to_lowercase());

        let mut config = json!({
            "group": "standard-personal",
            "personalModelIds": [],
            "modelOrder": [],
        });
        // Free-form providers start with an empty api-key access object
        // (new ApiKeyAccessConfig in config-service.ts).
        if template_id.is_none() {
            config["access"] = json!({ "type": "api-key" });
        }
        if let Some(initial) = input.get("initialConfig").filter(|v| v.is_object()) {
            config = overlay_config(&config, initial);
        }

        state.providers.push(PersonalProvider {
            id: id.clone(),
            template_id,
            name: label,
            enabled: true,
            config,
        });
        if !state.provider_order.contains(&id) {
            state.provider_order.push(id.clone());
        }
        state.revision += 1;
        self.persist(&state);
        let revision = state.revision;
        drop(state);

        Ok(json!({
            "providerId": id,
            "view": self.settings_view_at(revision),
        }))
    }

    fn save_overlay(&self, args: &[Value]) -> Result<Value, String> {
        let id = arg_str(args, 0)?;
        let patch = args.get(1).cloned().unwrap_or(json!({}));
        let metadata = args.get(2).cloned().unwrap_or(json!({}));
        if !patch.is_object() {
            return Err("invalid provider overlay patch".into());
        }
        self.mutate(move |state| {
            if let Some(provider) = state.providers.iter_mut().find(|p| p.id == id) {
                provider.config = overlay_config(&provider.config, &patch);
                if let Some(name) = metadata.get("providerName").and_then(Value::as_str) {
                    if !name.trim().is_empty() {
                        provider.name = name.trim().to_owned();
                    }
                }
                if let Some(enabled) = metadata.get("enabled").and_then(Value::as_bool) {
                    provider.enabled = enabled;
                }
            }
        })
    }

    fn delete_provider(&self, id: String) -> Result<Value, String> {
        self.mutate(move |state| {
            state.providers.retain(|p| p.id != id);
            state.provider_order.retain(|p| *p != id);
            state.models.retain(|m| m.provider_id != id);
        })
    }

    fn reorder_providers(&self, args: &[Value]) -> Result<Value, String> {
        let order: Vec<String> = args
            .first()
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        self.mutate(move |state| {
            state.provider_order = order;
        })
    }

    fn reorder_models(&self, args: &[Value]) -> Result<Value, String> {
        let id = arg_str(args, 0)?;
        let order: Vec<String> = args
            .get(1)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        self.mutate(move |state| {
            if let Some(provider) = state.providers.iter_mut().find(|p| p.id == id) {
                provider.config["modelOrder"] = json!(order);
            }
        })
    }

    fn add_model(&self, args: &[Value]) -> Result<Value, String> {
        let provider_id = arg_str(args, 0)?;
        let model_id = arg_str(args, 1)?;
        let config = args.get(2).cloned().unwrap_or(json!({}));
        if model_id.trim().is_empty() {
            return Err("model id is empty".into());
        }
        self.mutate(move |state| {
            let Some(provider) = state.providers.iter_mut().find(|p| p.id == provider_id) else {
                return;
            };
            let ids = provider
                .config
                .get("personalModelIds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut ids: Vec<Value> = ids
                .into_iter()
                .filter(|v| v.as_str() != Some(model_id.as_str()))
                .collect();
            ids.push(json!(model_id));
            provider.config["personalModelIds"] = Value::Array(ids);
            state
                .models
                .retain(|m| !(m.provider_id == provider_id && m.model_id == model_id));
            state.models.push(PersonalModel {
                provider_id,
                model_id,
                config,
            });
        })
    }

    fn rename_model(&self, provider_id: String, from: String, to: String) -> Result<Value, String> {
        self.mutate(move |state| {
            for model in &mut state.models {
                if model.provider_id == provider_id && model.model_id == from {
                    model.model_id = to.clone();
                }
            }
            if let Some(provider) = state.providers.iter_mut().find(|p| p.id == provider_id) {
                replace_in_string_array(&mut provider.config, "personalModelIds", &from, &to);
                replace_in_string_array(&mut provider.config, "modelOrder", &from, &to);
            }
        })
    }

    fn delete_model(&self, provider_id: String, model_id: String) -> Result<Value, String> {
        self.mutate(move |state| {
            state
                .models
                .retain(|m| !(m.provider_id == provider_id && m.model_id == model_id));
            if let Some(provider) = state.providers.iter_mut().find(|p| p.id == provider_id) {
                remove_from_string_array(&mut provider.config, "personalModelIds", &model_id);
                remove_from_string_array(&mut provider.config, "modelOrder", &model_id);
            }
        })
    }

    fn set_model_enabled(&self, args: &[Value]) -> Result<Value, String> {
        let provider_id = arg_str(args, 0)?;
        let model_id = arg_str(args, 1)?;
        let enabled = args
            .get(2)
            .and_then(Value::as_bool)
            .ok_or("missing enabled flag")?;
        self.mutate(move |state| {
            let model = state
                .models
                .iter_mut()
                .find(|m| m.provider_id == provider_id && m.model_id == model_id);
            match model {
                Some(m) => {
                    if !m.config.is_object() {
                        m.config = json!({});
                    }
                    m.config["enabled"] = json!(enabled);
                }
                None => state.models.push(PersonalModel {
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                    config: json!({ "enabled": enabled }),
                }),
            }
        })
    }

    fn save_model_draft(&self, input: Option<&Value>) -> Result<Value, String> {
        let input = input.cloned().ok_or("missing draft input")?;
        let provider_id = input
            .get("providerId")
            .and_then(Value::as_str)
            .ok_or("draft missing providerId")?
            .to_owned();
        let original = input
            .get("originalModelId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let next = input
            .get("nextModelId")
            .and_then(Value::as_str)
            .ok_or("draft missing nextModelId")?
            .to_owned();
        let personal_config = input.get("personalConfig").cloned().unwrap_or(json!({}));
        self.mutate(move |state| {
            if !original.is_empty() && original != next {
                for model in &mut state.models {
                    if model.provider_id == provider_id && model.model_id == original {
                        model.model_id = next.clone();
                    }
                }
                if let Some(provider) = state.providers.iter_mut().find(|p| p.id == provider_id) {
                    replace_in_string_array(&mut provider.config, "personalModelIds", &original, &next);
                    replace_in_string_array(&mut provider.config, "modelOrder", &original, &next);
                }
            }
            if let Some(provider) = state.providers.iter_mut().find(|p| p.id == provider_id) {
                if !provider.config.is_object() {
                    provider.config = json!({});
                }
                let entry = provider
                    .config
                    .as_object_mut()
                    .unwrap()
                    .entry("personalModelIds")
                    .or_insert_with(|| json!([]));
                if let Some(arr) = entry.as_array_mut() {
                    if !arr.iter().any(|v| v.as_str() == Some(next.as_str())) {
                        arr.push(json!(next));
                    }
                }
            }
            state
                .models
                .retain(|m| !(m.provider_id == provider_id && m.model_id == next));
            state.models.push(PersonalModel {
                provider_id,
                model_id: next,
                config: personal_config,
            });
        })
    }

    fn resolve_model_config(&self, input: Option<&Value>) -> Result<Value, String> {
        let input = input.cloned().ok_or("missing resolve input")?;
        let provider_id = input.get("providerId").and_then(Value::as_str).unwrap_or("");
        let model_id = input.get("modelId").and_then(Value::as_str).unwrap_or("");
        let draft = input.get("personalConfig");
        let state = self.inner.lock().map_err(|_| "store poisoned")?;
        let resolved = self.resolve_locked(&state);
        let provider = resolved
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .ok_or(format!("provider not found: {provider_id}"))?;
        let existing = provider.models.iter().find(|m| m.id == model_id);
        let inherited = match existing {
            Some(model) => model.builtin_effective.clone(),
            None => {
                let mut chain = default_model_config(model_id);
                let api_type = get_path(&provider.effective, &["api", "type"]).and_then(Value::as_str);
                let base_url = get_path(&provider.effective, &["api", "baseUrl"])
                    .and_then(Value::as_str)
                    .map(normalize_base_url);
                for rule in &self.catalog.rules {
                    if rule_matches(
                        rule,
                        model_id,
                        api_type,
                        base_url.as_deref(),
                        provider.template_id.as_deref(),
                        &provider.id,
                    ) {
                        chain = overlay_config(&chain, &rule.config);
                    }
                }
                chain
            }
        };
        let effective = match draft {
            Some(d) if d.is_object() => overlay_config(&inherited, d),
            _ => existing.map(|m| m.effective.clone()).unwrap_or_else(|| inherited.clone()),
        };
        Ok(json!({
            "inheritedConfig": inherited,
            "effectiveConfig": effective,
            "issues": model_issues(&effective),
        }))
    }

    pub fn connectivity_target(
        &self,
        input: Option<&Value>,
    ) -> Result<(zcode_core::ProviderProfile, String), Value> {
        let input = input.cloned().unwrap_or(Value::Null);
        let provider_id = input.get("providerId").and_then(Value::as_str).unwrap_or("");
        let model_id = input.get("modelId").and_then(Value::as_str).unwrap_or("");
        let state = self.inner.lock().map_err(|_| {
            json!({ "success": false, "error": { "code": "provider-unavailable", "message": "Provider store lock poisoned" } })
        })?;
        let resolved = self.resolve_locked(&state);
        let Some(provider) = resolved.providers.iter().find(|p| p.id == provider_id) else {
            return Err(json!({
                "success": false,
                "error": { "code": "provider-unavailable", "message": format!("Provider not found: {provider_id}") }
            }));
        };
        // Allow testing disabled or draft providers and honor model-level / inline draft overrides.
        let effective = provider
            .models
            .iter()
            .find(|m| m.id == model_id)
            .map(|m| &m.effective)
            .unwrap_or(&provider.effective);

        let base_url = input
            .get("baseUrl")
            .and_then(Value::as_str)
            .or_else(|| get_path(effective, &["api", "baseUrl"]).and_then(Value::as_str))
            .or_else(|| get_path(&provider.effective, &["api", "baseUrl"]).and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
        if base_url.is_empty() {
            return Err(json!({
                "success": false,
                "error": { "code": "provider-unavailable", "message": "Provider base URL is empty." }
            }));
        }
        let api_key_raw = input
            .get("apiKey")
            .and_then(Value::as_str)
            .or_else(|| get_path(effective, &["access", "apiKey"]).and_then(Value::as_str))
            .or_else(|| get_path(&provider.effective, &["access", "apiKey"]).and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
        let extra_keys = input
            .get("apiKeys")
            .or_else(|| get_path(effective, &["access", "apiKeys"]))
            .or_else(|| get_path(&provider.effective, &["access", "apiKeys"]));
        let (api_key, key_pool, pool_policy) = build_provider_key_pool(&api_key_raw, extra_keys);
        let api_type = input
            .get("apiType")
            .and_then(Value::as_str)
            .or_else(|| get_path(effective, &["api", "type"]).and_then(Value::as_str))
            .or_else(|| get_path(&provider.effective, &["api", "type"]).and_then(Value::as_str))
            .unwrap_or("openai-chat-completions");
        let format = match api_type {
            "anthropic-messages" => zcode_core::ApiFormat::AnthropicMessages,
            "openai-responses" => zcode_core::ApiFormat::OpenAiResponses,
            _ => zcode_core::ApiFormat::OpenAiChat,
        };
        let models = if model_id.is_empty() {
            provider
                .models
                .iter()
                .map(|m| m.id.trim().to_owned())
                .filter(|id| !id.is_empty())
                .collect()
        } else {
            vec![model_id.to_owned()]
        };
        let profile = zcode_core::ProviderProfile {
            id: provider.id.clone(),
            name: provider.name.clone(),
            base_url,
            format,
            api_key,
            models,
            enabled: provider.enabled,
            pool_policy,
            key_pool,
            rr_cursor: 0,
        };
        Ok((profile, model_id.to_owned()))
    }

    /// Exports all enabled personal providers & their executable models as
    /// `zcode_core::ProviderProfile`s so `AgentRuntime` executes with UI settings.
    pub fn context_windows(&self) -> std::collections::HashMap<(String,String),u64> {
        let mut windows = std::collections::HashMap::new();
        if let Ok(state) = self.inner.lock() {
            for provider in self.resolve_locked(&state).providers {
                for model in provider.models {
                    if let Some(size) = get_path(&model.effective, &["properties","contextWindow"]).and_then(Value::as_u64).filter(|n| *n>0) {
                        windows.insert((provider.id.clone(),model.id), size);
                    }
                }
            }
        }
        windows
    }

    pub fn export_core_profiles(&self) -> Vec<zcode_core::ProviderProfile> {
        let Ok(state) = self.inner.lock() else {
            return Vec::new();
        };
        let resolved = self.resolve_locked(&state);
        let mut out = Vec::new();
        for provider in &resolved.providers {
            if !provider.enabled {
                continue;
            }
            let base_url = get_path(&provider.effective, &["api", "baseUrl"])
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if base_url.is_empty() {
                continue;
            }
            let api_key_raw = get_path(&provider.effective, &["access", "apiKey"])
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let extra_keys = get_path(&provider.effective, &["access", "apiKeys"]);
            let (api_key, key_pool, pool_policy) = build_provider_key_pool(&api_key_raw, extra_keys);
            let api_type = get_path(&provider.effective, &["api", "type"])
                .and_then(Value::as_str)
                .unwrap_or("openai-chat-completions");
            let format = match api_type {
                "anthropic-messages" => zcode_core::ApiFormat::AnthropicMessages,
                "openai-responses" => zcode_core::ApiFormat::OpenAiResponses,
                _ => zcode_core::ApiFormat::OpenAiChat,
            };
            let models: Vec<String> = provider
                .models
                .iter()
                .filter(|m| m.executable)
                .map(|m| m.id.clone())
                .collect();
            out.push(zcode_core::ProviderProfile {
                id: provider.id.clone(),
                name: provider.name.clone(),
                base_url,
                format,
                api_key,
                models,
                enabled: true,
                pool_policy,
                key_pool,
                rr_cursor: 0,
            });
        }
        out
    }

    pub fn record_model_health(&self, provider_id: &str, model_id: &str, entry: Value) {
        if let Ok(mut map) = self.health_cache.lock() {
            map.insert((provider_id.to_owned(), model_id.to_owned()), entry);
        }
    }

    pub fn health_snapshot(&self) -> Value {
        let mut obj = Map::new();
        if let Ok(map) = self.health_cache.lock() {
            for ((provider_id, model_id), val) in map.iter() {
                obj.insert(format!("{provider_id}::{model_id}"), val.clone());
            }
        }
        Value::Object(obj)
    }

    // -- model-selection ------------------------------------------------------

    fn model_selection(&self, method: &str, args: Vec<Value>) -> Result<Value, String> {
        match method {
            "getView" => {
                let input = args.first().cloned().unwrap_or(Value::Null);
                let state = self.inner.lock().map_err(|_| "store poisoned")?;
                let resolved = self.resolve_locked(&state);
                let revision = state.revision;
                drop(state);
                let view = self.selection_view(&resolved, revision);
                Ok(apply_selection_input(view, input.get("selection")))
            }
            _ => Err(format!("model-selection.{method} is not implemented by zcode-rust yet")),
        }
    }

    // -- resolution -----------------------------------------------------------

    fn settings_view(&self) -> Value {
        let state = self.inner.lock().unwrap();
        let resolved = self.resolve_locked(&state);
        let revision = state.revision;
        self.settings_view_at_revision(&resolved, revision)
    }

    fn settings_view_at(&self, revision: u64) -> Value {
        let state = self.inner.lock().unwrap();
        let resolved = self.resolve_locked(&state);
        self.settings_view_at_revision(&resolved, revision)
    }

    fn resolve_locked(&self, state: &State) -> Resolved {
        let mut providers: Vec<ResolvedProvider> = Vec::new();
        // personal providers, honouring provider_order
        let order_index = |id: &str| state.provider_order.iter().position(|p| p == id);
        let mut personals: Vec<&PersonalProvider> = state.providers.iter().collect();
        personals.sort_by_key(|p| {
            (
                order_index(&p.id).unwrap_or(usize::MAX),
                p.id.clone(),
            )
        });
        for personal in personals {
            providers.push(self.resolve_personal(state, personal));
        }
        Resolved { providers }
    }

    fn resolve_personal(&self, state: &State, personal: &PersonalProvider) -> ResolvedProvider {
        let template = personal
            .template_id
            .as_deref()
            .and_then(|t| self.catalog.template(t));
        let mut effective = match template {
            Some(t) => overlay_config(&t.config, &personal.config),
            None => personal.config.clone(),
        };
        // logo inference (resolver.ts:210-229): a provider without a logo whose
        // api.type+baseUrl uniquely matches a template adopts that logo.
        if effective.get("logo").is_none() {
            let api_type = get_path(&effective, &["api", "type"]).and_then(|v| v.as_str().map(str::to_owned));
            let base_url = get_path(&effective, &["api", "baseUrl"]).and_then(|v| v.as_str().map(normalize_base_url));
            if let (Some(at), Some(bu)) = (api_type, base_url) {
                let matches: Vec<&Template> = self
                    .catalog
                    .templates
                    .iter()
                    .filter(|t| {
                        let ta = t.config.get("api");
                        ta.and_then(|v| v.get("type")).and_then(Value::as_str) == Some(at.as_str())
                            && ta
                                .and_then(|v| v.get("baseUrl"))
                                .and_then(Value::as_str)
                                .map(normalize_base_url)
                                == Some(bu.clone())
                    })
                    .collect();
                if matches.len() == 1 {
                    if let Some(logo) = matches[0].config.get("logo") {
                        effective["logo"] = logo.clone();
                    }
                }
            }
        }
        if effective.get("group").is_none() {
            effective["group"] = json!("standard-personal");
        }

        let provider_issues = provider_issues(&effective);
        let provider_executable = personal.enabled && provider_issues.is_empty();

        // Model id assembly: template builtin ids + personal ids, ordered via
        // resolveOwnedOrder (unsorted builtins first, ordered, unsorted personals last).
        let builtin_ids: Vec<String> = str_array(&effective, "builtinModelIds");
        let personal_ids_raw: Vec<String> = str_array(&effective, "personalModelIds");
        let requested: Vec<String> = str_array(&effective, "modelOrder");
        let ordered = resolve_owned_order(builtin_ids, personal_ids_raw, requested);

        let visibility = get_path(&effective, &["visibility"])
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "visible".to_owned());

        let models: Vec<ResolvedModel> = ordered
            .iter()
            .map(|model_id| {
                let mut chain = default_model_config(model_id);
                for rule in &self.catalog.rules {
                    if rule_matches(
                        rule,
                        model_id,
                        get_path(&effective, &["api", "type"]).and_then(Value::as_str),
                        get_path(&effective, &["api", "baseUrl"]).and_then(Value::as_str).map(normalize_base_url).as_deref(),
                        personal.template_id.as_deref(),
                        &personal.id,
                    ) {
                        let next = rule.config.clone();
                        chain = overlay_config(&chain, &next);
                    }
                }
                let builtin_effective = chain.clone();
                let exact = state
                    .models
                    .iter()
                    .find(|m| m.provider_id == personal.id && m.model_id == *model_id);
                let eff = match exact {
                    Some(m) => overlay_config(&builtin_effective, &m.config),
                    None => builtin_effective.clone(),
                };
                let is_builtin = builtin_ids_initial(&effective).contains(model_id);
                let model_ok = model_issues(&eff).is_empty();
                let enabled = eff.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                let executable = provider_executable && enabled && model_ok;
                ResolvedModel {
                    id: model_id.clone(),
                    builtin: is_builtin,
                    enabled,
                    executable,
                    selectable: executable && visibility != "hidden",
                    effective: eff,
                    builtin_effective,
                    personal_exact: exact.map(|m| m.config.clone()),
                }
            })
            .collect();

        ResolvedProvider {
            id: personal.id.clone(),
            name: personal.name.clone(),
            template_id: personal.template_id.clone(),
            enabled: personal.enabled,
            executable: provider_executable,
            visibility,
            effective,
            personal: personal.config.clone(),
            issues: provider_issues,
            models,
        }
    }

    fn settings_view_at_revision(&self, resolved: &Resolved, revision: u64) -> Value {
        let templates: Vec<Value> = self
            .catalog
            .templates
            .iter()
            .map(|t| {
                json!({
                    "templateId": t.template_id,
                    "templateNameMap": t.name_map,
                    "config": t.config,
                })
            })
            .collect();
        let providers: Vec<Value> = resolved
            .providers
            .iter()
            .filter(|p| p.visibility != "hidden")
            .map(settings_provider_row)
            .collect();
        let order: Vec<String> = resolved
            .providers
            .iter()
            .filter(|p| {
                get_path(&p.effective, &["group"]).and_then(Value::as_str) == Some("standard-personal")
            })
            .map(|p| p.id.clone())
            .collect();
        json!({
            "revision": revision,
            "providerTemplates": templates,
            "providerOrder": order,
            "providers": providers,
        })
    }

    fn selection_view(&self, resolved: &Resolved, revision: u64) -> Value {
        let mut providers: Vec<Value> = Vec::new();
        let mut preferred: Option<Value> = None;
        for p in &resolved.providers {
            if !p.executable || p.visibility == "hidden" || !p.issues.is_empty() {
                continue;
            }
            let models: Vec<&ResolvedModel> = p.models.iter().filter(|m| m.executable).collect();
            if models.is_empty() {
                continue;
            }
            let serialized_models: Vec<Value> = models
                .iter()
                .map(|m| json!({ "modelId": m.id, "config": serialize_registry_model(&m.effective) }))
                .collect();
            if preferred.is_none() {
                let first = models[0];
                let level = last_reasoning_level(&first.effective);
                preferred = Some(json!({
                    "providerId": p.id,
                    "modelId": first.id,
                    "options": { "reasoningLevel": level },
                }));
            }
            providers.push(json!({
                "providerId": p.id,
                "providerName": p.name,
                "templateId": p.template_id,
                "config": serialize_registry_provider(&p.effective),
                "models": serialized_models,
            }));
        }
        let mut view = json!({
            "revision": revision,
            "providers": providers,
        });
        if let Some(selection) = preferred {
            view["preferredSelection"] = selection;
        }
        view
    }
}

// ---------------------------------------------------------------------------
// Resolution intermediates
// ---------------------------------------------------------------------------

struct ResolvedModel {
    id: String,
    builtin: bool,
    enabled: bool,
    executable: bool,
    selectable: bool,
    effective: Value,
    builtin_effective: Value,
    personal_exact: Option<Value>,
}

struct ResolvedProvider {
    id: String,
    name: String,
    template_id: Option<String>,
    enabled: bool,
    executable: bool,
    visibility: String,
    effective: Value,
    personal: Value,
    issues: Vec<Value>,
    models: Vec<ResolvedModel>,
}

struct Resolved {
    providers: Vec<ResolvedProvider>,
}

fn settings_provider_row(p: &ResolvedProvider) -> Value {
    let models: Vec<Value> = p
        .models
        .iter()
        .map(|m| {
        let mut row = json!({
            "kind": "candidate",
            "modelId": m.id,
            "builtin": m.builtin,
            "enabled": m.enabled,
            "executable": m.executable,
            "selectable": m.selectable,
            "issues": model_issues(&m.effective),
            "effectiveConfig": serialize_registry_model(&m.effective),
            "effectiveBuiltinConfig": serialize_registry_model(&m.builtin_effective),
        });
        if let Some(exact) = &m.personal_exact {
            row["personalExactConfig"] = exact.clone();
        }
        row
        })
        .collect();
    json!({
        "providerId": p.id,
        "providerName": p.name,
        "templateId": p.template_id,
        "enabled": p.enabled,
        "executable": p.executable,
        "issues": p.issues,
        "personalConfig": p.personal,
        "effectiveConfig": serialize_registry_provider(&p.effective),
        "models": models,
    })
}

fn serialize_registry_provider(effective: &Value) -> Value {
    let mut out = json!({ "group": get_path(effective, &["group"]).cloned().unwrap_or(json!("standard-personal")) });
    if let Some(logo) = effective.get("logo").filter(|v| !v.is_null()) {
        out["logo"] = logo.clone();
    }
    match get_path(effective, &["access", "type"]).and_then(Value::as_str) {
        Some("zhipu-account") => {
            out["access"] = json!({
                "type": "zhipu-account",
                "accountType": get_path(effective, &["access", "accountType"]).cloned().unwrap_or(Value::Null),
                "mode": get_path(effective, &["access", "mode"]).cloned().unwrap_or(Value::Null),
                "entitled": get_path(effective, &["access", "entitled"]).cloned().unwrap_or(json!(false)),
            });
        }
        other => {
            let mut access = json!({
                "type": other.unwrap_or("api-key"),
                "apiKey": get_path(effective, &["access", "apiKey"]).cloned().unwrap_or(Value::Null),
            });
            if let Some(url) = get_path(effective, &["access", "apiKeyManagementUrl"]).filter(|v| !v.is_null()) {
                access["apiKeyManagementUrl"] = url.clone();
            }
            out["access"] = access;
        }
    }
    out["api"] = json!({
        "type": get_path(effective, &["api", "type"]).cloned().unwrap_or(Value::Null),
        "baseUrl": get_path(effective, &["api", "baseUrl"]).cloned().unwrap_or(Value::Null),
    });
    for key in ["builtinModelIds", "personalModelIds", "modelOrder"] {
        if let Some(arr) = effective.get(key).filter(|v| v.is_array()) {
            out[key] = arr.clone();
        }
    }
    if let Some(visibility) = effective.get("visibility").filter(|v| !v.is_null()) {
        out["visibility"] = visibility.clone();
    }
    out
}

fn serialize_registry_model(effective: &Value) -> Value {
    let get = |path: &[&str]| get_path(effective, path).cloned();
    json!({
        "enabled": get(&["enabled"]).unwrap_or(json!(true)),
        "properties": {
            "requiresMfjsToolSchema": get(&["properties", "requiresMfjsToolSchema"]).unwrap_or(json!(false)),
            "contextWindow": get(&["properties", "contextWindow"]).unwrap_or(Value::Null),
            "inputFormat": {
                "supportsText": get(&["properties", "inputFormat", "supportsText"]).unwrap_or(json!(true)),
                "supportsImage": get(&["properties", "inputFormat", "supportsImage"]).unwrap_or(json!(false)),
                "supportsVideo": get(&["properties", "inputFormat", "supportsVideo"]).unwrap_or(json!(false)),
                "supportsAudio": get(&["properties", "inputFormat", "supportsAudio"]).unwrap_or(json!(false)),
                "supportsPdf": get(&["properties", "inputFormat", "supportsPdf"]).unwrap_or(json!(false)),
            },
            "outputFormat": {
                "supportsText": get(&["properties", "outputFormat", "supportsText"]).unwrap_or(json!(true)),
            },
            "supportsToolCall": get(&["properties", "supportsToolCall"]).unwrap_or(json!(true)),
            "supportsJsonSchemaOutput": get(&["properties", "supportsJsonSchemaOutput"]).unwrap_or(json!(false)),
            "supportsNativeWebSearch": get(&["properties", "supportsNativeWebSearch"]).unwrap_or(json!(false)),
            "supportsMidConversationSystem": get(&["properties", "supportsMidConversationSystem"]).unwrap_or(json!(false)),
        },
        "optionSpecs": {
            "reasoningLevel": get(&["optionSpecs", "reasoningLevel"]).unwrap_or(json!({ "values": ["disabled", "enabled"] })),
            "maxOutputTokens": get(&["optionSpecs", "maxOutputTokens"]).unwrap_or(json!({ "max": 65536 })),
        },
    })
}

// ---------------------------------------------------------------------------
// Validation (completeProviderConfigDataSchema / completeModelConfigDataSchema
// equivalents; issues use the ConfigValidationIssue shape)
// ---------------------------------------------------------------------------

fn issue(code: &str, path: &[&str], message: String) -> Value {
    json!({ "code": code, "path": path, "message": message })
}

fn provider_issues(effective: &Value) -> Vec<Value> {
    let mut issues = Vec::new();
    if get_path(effective, &["group"]).is_none() {
        issues.push(issue("required-field-missing", &["group"], "missing required config group".into()));
    }
    let api_type = get_path(effective, &["api", "type"]).and_then(Value::as_str).map(str::to_owned);
    match api_type.as_deref() {
        None => issues.push(issue("required-field-missing", &["api", "type"], "missing required config api.type".into())),
        Some(t) if !API_TYPES.contains(&t) => {
            issues.push(issue("invalid-config", &["api", "type"], format!("unsupported api type {t}")))
        }
        _ => {}
    }
    let base_url = get_path(effective, &["api", "baseUrl"]).and_then(Value::as_str).map(str::to_owned);
    match base_url.as_deref() {
        None | Some("") => issues.push(issue("required-field-missing", &["api", "baseUrl"], "missing required config api.baseUrl".into())),
        Some(u) if !(u.starts_with("http://") || u.starts_with("https://")) => {
            issues.push(issue("invalid-url", &["api", "baseUrl"], format!("invalid baseUrl: {u}")))
        }
        _ => {}
    }
    match get_path(effective, &["access", "type"]).and_then(Value::as_str) {
        None => issues.push(issue("required-field-missing", &["access"], "missing required config access".into())),
        Some("zhipu-account") => {
            for field in ["accountType", "mode", "entitled"] {
                if get_path(effective, &["access", field]).is_none() {
                    issues.push(issue("required-field-missing", &["access", field], format!("missing access.{field}")));
                }
            }
        }
        Some(_) => {
            let key = get_path(effective, &["access", "apiKey"]).and_then(Value::as_str).map(str::trim).unwrap_or("");
            if key.is_empty() {
                issues.push(issue("required-field-missing", &["access", "apiKey"], "missing required config access.apiKey".into()));
            }
        }
    }
    issues
}

fn model_issues(effective: &Value) -> Vec<Value> {
    let mut issues = Vec::new();
    let cw = get_path(effective, &["properties", "contextWindow"]);
    if !matches!(cw, Some(Value::Number(_))) {
        issues.push(issue("required-field-missing", &["properties", "contextWindow"], "missing contextWindow".into()));
    }
    for field in ["supportsText", "supportsImage", "supportsVideo", "supportsAudio", "supportsPdf"] {
        if !matches!(
            get_path(effective, &["properties", "inputFormat", field]),
            Some(Value::Bool(_))
        ) {
            issues.push(issue("required-field-missing", &["properties", "inputFormat", field], format!("missing inputFormat.{field}")));
        }
    }
    if !matches!(
        get_path(effective, &["properties", "outputFormat", "supportsText"]),
        Some(Value::Bool(_))
    ) {
        issues.push(issue("required-field-missing", &["properties", "outputFormat", "supportsText"], "missing outputFormat.supportsText".into()));
    }
    let values = get_path(effective, &["optionSpecs", "reasoningLevel", "values"]);
    if !matches!(values, Some(Value::Array(a)) if !a.is_empty()) {
        issues.push(issue("required-field-missing", &["optionSpecs", "reasoningLevel", "values"], "missing reasoningLevel.values".into()));
    }
    if get_path(effective, &["optionSpecs", "maxOutputTokens", "max"]).is_none() {
        issues.push(issue("required-field-missing", &["optionSpecs", "maxOutputTokens", "max"], "missing maxOutputTokens.max".into()));
    }
    issues
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn arg_str(args: &[Value], idx: usize) -> Result<String, String> {
    args.get(idx)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing positional argument #{idx}"))
}

fn get_path<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
        if current.is_null() {
            return None;
        }
    }
    Some(current)
}

fn str_array(config: &Value, key: &str) -> Vec<String> {
    config
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn builtin_ids_initial(effective: &Value) -> Vec<String> {
    str_array(effective, "builtinModelIds")
}

fn replace_in_string_array(config: &mut Value, key: &str, from: &str, to: &str) {
    if let Some(arr) = config.get_mut(key).and_then(Value::as_array_mut) {
        for item in arr.iter_mut() {
            if item.as_str() == Some(from) {
                *item = json!(to);
            }
        }
    }
}

fn remove_from_string_array(config: &mut Value, key: &str, value: &str) {
    if let Some(arr) = config.get_mut(key).and_then(Value::as_array_mut) {
        arr.retain(|item| item.as_str() != Some(value));
    }
}

/// Leaves owned by manual personal model rules (manual-model-config.ts):
/// a personal exact rule first clears them from the accumulated config.
fn normalize_seed(value: &str) -> String {
    let cleaned: String = value
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_owned();
    if cleaned.is_empty() {
        "new-provider".to_owned()
    } else {
        cleaned
    }
}

fn resolve_template_name(name_map: &Value, template_id: &str, locale: &str) -> String {
    name_map
        .get(locale)
        .or_else(|| name_map.get("en-US"))
        .and_then(Value::as_str)
        .unwrap_or(template_id)
        .to_owned()
}

fn normalize_base_url(url: &str) -> String {
    let mut out = url.trim().to_owned();
    // lowercase scheme://host, strip default ports, strip trailing slash
    if let Some(scheme_end) = out.find("://") {
        let (scheme, rest) = out.split_at(scheme_end + 3);
        let scheme_lower = scheme.to_lowercase();
        let host_end = rest.find('/').unwrap_or(rest.len());
        let (host, path) = rest.split_at(host_end);
        let mut host_lower = host.to_lowercase();
        if host_lower.ends_with(":443") && scheme_lower.starts_with("https") {
            host_lower.truncate(host_lower.len() - 4);
        } else if host_lower.ends_with(":80") && scheme_lower.starts_with("http") {
            host_lower.truncate(host_lower.len() - 3);
        }
        out = format!("{scheme_lower}{host_lower}{path}");
    }
    while out.len() > out.find("://").map_or(0, |i| i + 3) && out.ends_with('/') {
        out.pop();
    }
    out
}

fn rule_matches(
    rule: &ModelRule,
    model_id: &str,
    api_type: Option<&str>,
    base_url: Option<&str>,
    template_id: Option<&str>,
    provider_id: &str,
) -> bool {
    if let Some(re) = &rule.model_re {
        if !re.is_match(model_id) {
            return false;
        }
    }
    if let Some(want) = &rule.api_type {
        if api_type != Some(want.as_str()) {
            return false;
        }
    }
    if let Some(re) = &rule.base_url_re {
        match base_url {
            Some(u) if re.is_match(u) => {}
            _ => return false,
        }
    }
    if let Some(want) = &rule.template_id {
        if template_id != Some(want.as_str()) {
            return false;
        }
    }
    if let Some(want) = &rule.provider_id {
        if provider_id != want.as_str() {
            return false;
        }
    }
    true
}

/// resolveOwnedOrder (owned-order.ts): unsorted builtins first, then the
/// requested order, then unsorted personals.
fn resolve_owned_order(builtin: Vec<String>, personal: Vec<String>, requested: Vec<String>) -> Vec<String> {
    let builtin_set: std::collections::HashSet<&String> = builtin.iter().collect();
    let personal: Vec<String> = personal.into_iter().filter(|p| !builtin_set.contains(p)).collect();
    let members: std::collections::HashSet<&String> = builtin.iter().chain(personal.iter()).collect();
    let mut seen = std::collections::HashSet::new();
    let ordered: Vec<String> = requested
        .into_iter()
        .filter(|id| members.contains(id) && seen.insert(id.clone()))
        .collect();
    let ordered_set: std::collections::HashSet<String> = ordered.iter().cloned().collect();
    let mut result: Vec<String> = Vec::new();
    result.extend(builtin.into_iter().filter(|id| !ordered_set.contains(id)));
    result.extend(ordered);
    result.extend(personal.into_iter().filter(|id| !ordered_set.contains(id)));
    result
}

fn last_reasoning_level(model_config: &Value) -> Value {
    get_path(model_config, &["optionSpecs", "reasoningLevel", "values"])
        .and_then(Value::as_array)
        .and_then(|arr| arr.last().cloned())
        .unwrap_or(json!("high"))
}

/// model-selection.getView(input) adds effectiveSelection/selectionIssue when
/// the composer passes its current selection (effective-model-selection.ts).
fn apply_selection_input(mut view: Value, selection: Option<&Value>) -> Value {
    let Some(selection) = selection.filter(|s| !s.is_null()) else {
        view["effectiveSelection"] = json!(null);
        view["selectionIssue"] = json!("selection-missing");
        return view;
    };
    let provider_id = selection.get("providerId").and_then(Value::as_str).unwrap_or("");
    let model_id = selection.get("modelId").and_then(Value::as_str).unwrap_or("");
    let provider = view
        .get("providers")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|p| p.get("providerId").and_then(Value::as_str) == Some(provider_id)));
    let Some(provider) = provider else {
        view["effectiveSelection"] = json!(null);
        view["selectionIssue"] = json!("provider-not-found");
        return view;
    };
    let model = provider
        .get("models")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|m| m.get("modelId").and_then(Value::as_str) == Some(model_id)));
    let Some(model) = model else {
        view["effectiveSelection"] = json!(null);
        view["selectionIssue"] = json!("model-not-found");
        return view;
    };
    let requested_level = selection
        .get("options")
        .and_then(|o| o.get("reasoningLevel"))
        .and_then(Value::as_str);
    let values: Vec<String> = model
        .get("config")
        .and_then(|c| c.get("optionSpecs"))
        .and_then(|s| s.get("reasoningLevel"))
        .and_then(|r| r.get("values"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    // Same as upstream effective-model-selection.ts: a bad effort level is
    // reported in selectionIssue but never drops the chosen model.
    let mut effective = json!({ "providerId": provider_id, "modelId": model_id });
    match requested_level {
        Some(level) if values.iter().any(|v| v == level) => {
            effective["options"] = json!({ "reasoningLevel": level });
        }
        Some(_) => view["selectionIssue"] = json!("reasoning-level-not-supported"),
        None => view["selectionIssue"] = json!("reasoning-level-missing"),
    }
    view["effectiveSelection"] = effective;
    view
}

fn default_model_config(model_id: &str) -> Value {
    let lower = model_id.to_ascii_lowercase();
    let supports_image = lower.contains("gemini")
        || lower.contains("claude")
        || lower.contains("gpt-4o")
        || lower.contains("gpt-4.1")
        || lower.contains("gpt-5")
        || lower.contains("gpt-6")
        || lower.contains("glm-4v")
        || lower.contains("glm-5")
        || lower.contains("vision")
        || lower.contains("-vl");
    json!({
        "enabled": true,
        "properties": {
            "contextWindow": 131072,
            "inputFormat": {
                "supportsText": true,
                "supportsImage": supports_image,
                "supportsVideo": false,
                "supportsAudio": false,
                "supportsPdf": false,
            },
            "outputFormat": {
                "supportsText": true,
            },
        },
        "optionSpecs": {
            "reasoningLevel": {
                "values": ["low", "medium", "high", "max"],
            },
            "maxOutputTokens": {
                "max": 8192,
            },
        },
    })
}


/// Parses one or more API keys from primary `apiKey` (newline/comma/semicolon separated)
/// plus optional `access.apiKeys` array into `(primary_key, key_pool, pool_policy)`.
fn build_provider_key_pool(
    primary_raw: &str,
    extra: Option<&Value>,
) -> (String, Vec<zcode_core::KeySlot>, zcode_core::PoolPolicy) {
    let mut keys: Vec<String> = Vec::new();
    let mut push_key = |raw: &str| {
        for part in raw.split(|c| matches!(c, '\n' | '\r' | ',' | ';')) {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !keys.iter().any(|k| k == trimmed) {
                keys.push(trimmed.to_owned());
            }
        }
    };
    push_key(primary_raw);
    if let Some(arr) = extra.and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                push_key(s);
            }
        }
    }
    let primary = keys.first().cloned().unwrap_or_default();
    if keys.len() <= 1 {
        return (primary, Vec::new(), zcode_core::PoolPolicy::Smart);
    }
    let slots = keys
        .into_iter()
        .enumerate()
        .map(|(idx, api_key)| zcode_core::KeySlot {
            id: format!("key-{}", idx + 1),
            label: format!("Key #{}", idx + 1),
            api_key,
            enabled: true,
            paused_until: 0,
            last_status: 0,
            latency_ms: 0,
            requests: 0,
            failures: 0,
        })
        .collect();
    (primary, slots, zcode_core::PoolPolicy::RoundRobin)
}

#[cfg(test)]
mod selection_input_tests {
    use super::*;

    #[test]
    fn custom_model_with_empty_smart_config_is_selectable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("mkdir");
        std::fs::write(
            state_dir.join("providers.json"),
            serde_json::to_string(&json!({
                "revision": 1,
                "providers": [{
                    "providerId": "new-provider",
                    "providerName": "New provider",
                    "config": {
                        "access": { "apiKey": "sk-test", "type": "api-key" },
                        "api": { "baseUrl": "https://api.example.com/v1", "type": "openai-chat-completions" },
                        "group": "standard-personal",
                        "modelOrder": ["deepseek-v4.1-flash-1214"],
                        "personalModelIds": ["deepseek-v4.1-flash-1214"]
                    }
                }],
                "models": [{
                    "providerId": "new-provider",
                    "modelId": "deepseek-v4.1-flash-1214",
                    "config": {}
                }],
                "provider_order": ["new-provider"]
            }))
            .expect("json"),
        )
        .expect("write");

        let store = ProviderStore::open(dir.path(), &state_dir).expect("open");
        let Dispatch::Reply(view) = store.dispatch("model-selection", "getView", &json!([{}])) else {
            panic!("expected reply");
        };
        let providers = view["providers"].as_array().expect("providers");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0]["providerId"], "new-provider");
        assert_eq!(providers[0]["models"][0]["modelId"], "deepseek-v4.1-flash-1214");
        assert_eq!(view["preferredSelection"]["modelId"], "deepseek-v4.1-flash-1214");
    }

    #[test]
    fn bad_effort_level_keeps_the_chosen_model() {
        let view = json!({ "providers": [{ "providerId": "p", "models": [{
            "modelId": "m",
            "config": { "optionSpecs": { "reasoningLevel": { "values": ["low", "high"] } } }
        }] }] });
        for (options, issue) in [
            (json!({}), "reasoning-level-missing"),
            (json!({ "reasoningLevel": "max" }), "reasoning-level-not-supported"),
        ] {
            let selection = json!({ "providerId": "p", "modelId": "m", "options": options });
            let out = apply_selection_input(view.clone(), Some(&selection));
            assert_eq!(out["effectiveSelection"], json!({ "providerId": "p", "modelId": "m" }));
            assert_eq!(out["selectionIssue"], json!(issue));
        }
    }
}
