use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const TRANSIENT_BACKOFF_STEPS_SECS: &[u64] = &[15, 60, 300];
const AUTH_QUOTA_COOLDOWN_SECS: u64 = 3600;
const MODEL_NOT_FOUND_COOLDOWN_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCandidate {
    pub provider_id: String,
    pub model: String,
    pub priority: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteFailureKind {
    AuthError,
    QuotaExceeded,
    RateLimited,
    ServerError,
    ModelNotFound,
    Cancelled,
}

#[derive(Debug, Clone)]
struct CooldownEntry {
    consecutive_failures: u32,
    until: Instant,
    #[allow(dead_code)]
    last_kind: RouteFailureKind,
}

#[derive(Clone, Default)]
pub struct ProviderRouteState {
    entries: Arc<Mutex<HashMap<(String, String), CooldownEntry>>>,
}

impl ProviderRouteState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_failure(
        &self,
        provider_id: &str,
        model: &str,
        kind: RouteFailureKind,
    ) -> Duration {
        self.record_failure_at(provider_id, model, kind, Instant::now())
    }

    pub fn record_failure_at(
        &self,
        provider_id: &str,
        model: &str,
        kind: RouteFailureKind,
        now: Instant,
    ) -> Duration {
        if kind == RouteFailureKind::Cancelled {
            return Duration::ZERO;
        }

        let key = (provider_id.to_string(), model.to_string());
        let mut guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        let next_failures = guard
            .get(&key)
            .map(|e| e.consecutive_failures.saturating_add(1))
            .unwrap_or(1);

        let cooldown = match kind {
            RouteFailureKind::RateLimited | RouteFailureKind::ServerError => {
                let idx = (next_failures.saturating_sub(1) as usize)
                    .min(TRANSIENT_BACKOFF_STEPS_SECS.len() - 1);
                Duration::from_secs(TRANSIENT_BACKOFF_STEPS_SECS[idx])
            }
            RouteFailureKind::AuthError | RouteFailureKind::QuotaExceeded => {
                Duration::from_secs(AUTH_QUOTA_COOLDOWN_SECS)
            }
            RouteFailureKind::ModelNotFound => Duration::from_secs(MODEL_NOT_FOUND_COOLDOWN_SECS),
            RouteFailureKind::Cancelled => Duration::ZERO,
        };

        guard.insert(
            key,
            CooldownEntry {
                consecutive_failures: next_failures,
                until: now + cooldown,
                last_kind: kind,
            },
        );

        cooldown
    }

    pub fn record_success(&self, provider_id: &str, model: &str) {
        let key = (provider_id.to_string(), model.to_string());
        let mut guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(&key);
    }

    pub fn is_on_cooldown(&self, provider_id: &str, model: &str) -> bool {
        self.remaining_cooldown_at(provider_id, model, Instant::now())
            .is_some()
    }

    pub fn remaining_cooldown(&self, provider_id: &str, model: &str) -> Option<Duration> {
        self.remaining_cooldown_at(provider_id, model, Instant::now())
    }

    pub fn remaining_cooldown_at(
        &self,
        provider_id: &str,
        model: &str,
        now: Instant,
    ) -> Option<Duration> {
        let key = (provider_id.to_string(), model.to_string());
        let guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        if let Some(entry) = guard.get(&key) {
            if entry.until > now {
                return Some(entry.until.saturating_duration_since(now));
            }
        }
        None
    }

    pub fn reset_cooldowns(&self) {
        let mut guard = match self.entries.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clear();
    }
}

#[derive(Clone, Default)]
pub struct ProviderRouter {
    state: ProviderRouteState,
}

impl ProviderRouter {
    pub fn new(state: ProviderRouteState) -> Self {
        Self { state }
    }

    pub fn state(&self) -> &ProviderRouteState {
        &self.state
    }

    pub fn reset_cooldowns(&self) {
        self.state.reset_cooldowns();
    }

    pub fn record_failure(
        &self,
        provider_id: &str,
        model: &str,
        kind: RouteFailureKind,
    ) -> Duration {
        self.state.record_failure(provider_id, model, kind)
    }

    pub fn record_success(&self, provider_id: &str, model: &str) {
        self.state.record_success(provider_id, model);
    }

    pub fn plan_candidates(
        &self,
        requested_model: &str,
        primary_provider_id: &str,
        model_priorities: &HashMap<String, Vec<String>>,
        enabled_providers: &[String],
    ) -> Vec<RouteCandidate> {
        self.plan_candidates_at(
            requested_model,
            primary_provider_id,
            model_priorities,
            enabled_providers,
            Instant::now(),
        )
    }

    pub fn plan_candidates_at(
        &self,
        requested_model: &str,
        primary_provider_id: &str,
        model_priorities: &HashMap<String, Vec<String>>,
        enabled_providers: &[String],
        now: Instant,
    ) -> Vec<RouteCandidate> {
        let model_trimmed = requested_model.trim();
        if model_trimmed.is_empty() {
            return Vec::new();
        }

        let enabled_set: HashSet<&str> = enabled_providers
            .iter()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect();

        let mut ordered_providers: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        if let Some(configured_list) = model_priorities.get(model_trimmed) {
            for provider in configured_list {
                let p = provider.trim();
                if !p.is_empty() && enabled_set.contains(p) && seen.insert(p.to_string()) {
                    ordered_providers.push(p.to_string());
                }
            }
        }

        let primary = primary_provider_id.trim();
        if !primary.is_empty() && seen.insert(primary.to_string()) {
            if enabled_set.contains(primary)
                || (enabled_set.is_empty() && ordered_providers.is_empty())
            {
                ordered_providers.push(primary.to_string());
            }
        }

        let mut healthy: Vec<String> = Vec::new();
        let mut cooling: Vec<(String, Duration, usize)> = Vec::new();

        for (idx, provider_id) in ordered_providers.into_iter().enumerate() {
            match self
                .state
                .remaining_cooldown_at(&provider_id, model_trimmed, now)
            {
                None => healthy.push(provider_id),
                Some(rem) => cooling.push((provider_id, rem, idx)),
            }
        }

        cooling.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));

        let mut final_list = Vec::with_capacity(healthy.len() + cooling.len());
        for provider_id in healthy {
            let priority = final_list.len();
            final_list.push(RouteCandidate {
                provider_id,
                model: model_trimmed.to_string(),
                priority,
            });
        }
        for (provider_id, _, _) in cooling {
            let priority = final_list.len();
            final_list.push(RouteCandidate {
                provider_id,
                model: model_trimmed.to_string(),
                priority,
            });
        }

        final_list
    }

    pub fn is_retryable(kind: RouteFailureKind) -> bool {
        !matches!(kind, RouteFailureKind::Cancelled)
    }

    pub fn classify_http_status(status: u16, body: &str) -> RouteFailureKind {
        let lower = body.to_ascii_lowercase();

        match status {
            401 | 403 => {
                if contains_quota_signal(&lower) {
                    RouteFailureKind::QuotaExceeded
                } else {
                    RouteFailureKind::AuthError
                }
            }
            402 => RouteFailureKind::QuotaExceeded,
            404 => RouteFailureKind::ModelNotFound,
            429 => {
                if contains_quota_signal(&lower) {
                    RouteFailureKind::QuotaExceeded
                } else {
                    RouteFailureKind::RateLimited
                }
            }
            408 | 500..=599 => RouteFailureKind::ServerError,
            400 | 422 => {
                if lower.contains("model_not_found")
                    || lower.contains("model not found")
                    || lower.contains("does not exist")
                {
                    RouteFailureKind::ModelNotFound
                } else if contains_quota_signal(&lower) {
                    RouteFailureKind::QuotaExceeded
                } else if lower.contains("invalid_api_key") || lower.contains("unauthorized") {
                    RouteFailureKind::AuthError
                } else {
                    RouteFailureKind::ServerError
                }
            }
            _ => RouteFailureKind::ServerError,
        }
    }
}

fn contains_quota_signal(lower_body: &str) -> bool {
    lower_body.contains("insufficient_quota")
        || lower_body.contains("quota_exceeded")
        || lower_body.contains("quota exceeded")
        || lower_body.contains("billing_hard_limit")
        || lower_body.contains("credit balance is too low")
        || lower_body.contains("out of credits")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_backoff_and_auth_cooldown_durations() {
        let state = ProviderRouteState::new();
        let t0 = Instant::now();

        let d1 = state.record_failure_at("openai", "gpt-5", RouteFailureKind::RateLimited, t0);
        assert_eq!(d1, Duration::from_secs(15));

        let d2 = state.record_failure_at(
            "openai",
            "gpt-5",
            RouteFailureKind::ServerError,
            t0 + Duration::from_secs(16),
        );
        assert_eq!(d2, Duration::from_secs(60));

        let d3 = state.record_failure_at(
            "openai",
            "gpt-5",
            RouteFailureKind::RateLimited,
            t0 + Duration::from_secs(80),
        );
        assert_eq!(d3, Duration::from_secs(300));

        let d4 = state.record_failure_at(
            "openai",
            "gpt-5",
            RouteFailureKind::RateLimited,
            t0 + Duration::from_secs(400),
        );
        assert_eq!(d4, Duration::from_secs(300));

        let auth_d =
            state.record_failure_at("anthropic", "claude-4", RouteFailureKind::AuthError, t0);
        assert_eq!(auth_d, Duration::from_secs(3600));

        let quota_d =
            state.record_failure_at("openrouter", "claude-4", RouteFailureKind::QuotaExceeded, t0);
        assert_eq!(quota_d, Duration::from_secs(3600));

        let cancel_d =
            state.record_failure_at("local", "qwen", RouteFailureKind::Cancelled, t0);
        assert_eq!(cancel_d, Duration::ZERO);
        assert!(state.remaining_cooldown_at("local", "qwen", t0).is_none());

        state.reset_cooldowns();
        assert!(state
            .remaining_cooldown_at("anthropic", "claude-4", t0)
            .is_none());
    }

    #[test]
    fn plan_candidates_respects_priorities_enabled_cooldowns_and_fallback() {
        let state = ProviderRouteState::new();
        let router = ProviderRouter::new(state.clone());
        let now = Instant::now();

        let mut priorities = HashMap::new();
        priorities.insert(
            "claude-sonnet".to_string(),
            vec![
                "anthropic".to_string(),
                "disabled_prov".to_string(),
                "bedrock".to_string(),
                "openrouter".to_string(),
            ],
        );

        let enabled = vec![
            "anthropic".to_string(),
            "bedrock".to_string(),
            "openrouter".to_string(),
            "vertex".to_string(),
        ];

        state.record_failure_at("anthropic", "claude-sonnet", RouteFailureKind::AuthError, now);
        state.record_failure_at(
            "bedrock",
            "claude-sonnet",
            RouteFailureKind::RateLimited,
            now,
        );

        let plan = router.plan_candidates_at(
            "claude-sonnet",
            "vertex",
            &priorities,
            &enabled,
            now + Duration::from_secs(1),
        );

        let ids: Vec<&str> = plan.iter().map(|c| c.provider_id.as_str()).collect();
        assert_eq!(ids, vec!["openrouter", "vertex", "bedrock", "anthropic"]);
        assert_eq!(plan[0].priority, 0);
        assert_eq!(plan[3].priority, 3);
    }

    #[test]
    fn fallback_to_primary_when_model_priorities_missing() {
        let router = ProviderRouter::default();
        let priorities = HashMap::new();
        let enabled = vec!["openai".to_string(), "deepseek".to_string()];

        let plan = router.plan_candidates("deepseek-coder", "deepseek", &priorities, &enabled);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].provider_id, "deepseek");
        assert_eq!(plan[0].model, "deepseek-coder");
    }

    #[test]
    fn status_classification_and_retryability() {
        assert_eq!(
            ProviderRouter::classify_http_status(401, "invalid api key"),
            RouteFailureKind::AuthError
        );
        assert_eq!(
            ProviderRouter::classify_http_status(403, "Forbidden"),
            RouteFailureKind::AuthError
        );
        assert_eq!(
            ProviderRouter::classify_http_status(402, "Payment required"),
            RouteFailureKind::QuotaExceeded
        );
        assert_eq!(
            ProviderRouter::classify_http_status(
                429,
                r#"{"error":{"code":"insufficient_quota"}}"#
            ),
            RouteFailureKind::QuotaExceeded
        );
        assert_eq!(
            ProviderRouter::classify_http_status(429, "Too Many Requests"),
            RouteFailureKind::RateLimited
        );
        assert_eq!(
            ProviderRouter::classify_http_status(404, "model not found"),
            RouteFailureKind::ModelNotFound
        );
        assert_eq!(
            ProviderRouter::classify_http_status(503, "Bad Gateway"),
            RouteFailureKind::ServerError
        );

        assert!(!ProviderRouter::is_retryable(RouteFailureKind::Cancelled));
        assert!(ProviderRouter::is_retryable(RouteFailureKind::AuthError));
        assert!(ProviderRouter::is_retryable(RouteFailureKind::QuotaExceeded));
        assert!(ProviderRouter::is_retryable(RouteFailureKind::RateLimited));
        assert!(ProviderRouter::is_retryable(RouteFailureKind::ServerError));
        assert!(ProviderRouter::is_retryable(RouteFailureKind::ModelNotFound));
    }
}
