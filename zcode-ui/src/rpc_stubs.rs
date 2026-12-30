//! Fallback RPC stub registry for `@zcode/web` channels that are not yet backed
//! by full Rust host subsystems.
//!
//! Keeping all prototype stubs in one place makes it trivial to audit what is
//! still mocked and replace channels with real implementations incrementally.

use serde_json::{Value, json};
use std::path::Path;

#[allow(dead_code)]
pub(crate) enum Stub {
    Success,
    Error,
    Ignore,
}

pub(crate) fn log_unknown(channel: &str, method: &str, arg: Option<&Value>, event: bool) {
    let rendered = serde_json::to_string(&arg.cloned().unwrap_or(Value::Null)).unwrap_or_default();
    let arg: String = rendered.chars().take(200).collect();
    eprintln!(
        "[rpc] {} {}.{} arg={arg}",
        if event { "listen" } else { "call  " },
        channel,
        method
    );
}

fn host_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn host_homedir() -> String {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "C:\\Users\\Public".into()
            } else {
                "/root".into()
            }
        })
}

/// Minimal stub layer. Every startup call the SPA makes is answered so the
/// shell renders; anything unhandled is reported in the log so the table can
/// be extended without guessing.
pub(crate) fn stub_call(
    channel: &str,
    method: &str,
    arg: Value,
    _workspace: &Path,
    _version: &str,
) -> (Stub, Value) {
    // Success responses must carry an application-level shape the client
    // destructures; tune per call-site as the browser log dictates.
    let data = match (channel, method) {
        // Plugin Marketplace section: ZCodePluginsListResult / OverviewResult
        // strict schemas (packages/shared/src/zcode-protocol/index.ts).
        ("plugin-management", "listPlugins") => json!({ "plugins": [], "diagnostics": [] }),
        ("plugin-management", "getPluginsOverview") => json!({
            "marketplaces": [],
            "availablePlugins": [],
            "installedPlugins": [],
            "restorableBuiltins": [],
            "diagnostics": [],
            "capability": { "supported": false, "reason": "offline host" },
        }),
        ("plugin-management", _) => json!({ "plugins": [], "diagnostics": [] }),
        // OffPeakCodingPlanSupport union: honest unsupported state.
        ("off-peak-task", "getCodingPlanSupport") => json!({
            "supported": false,
            "reason": "connection_unavailable",
        }),
        ("remote-projects", "readDirectory") => json!({ "hosts": [], "entries": [] }),
        ("broadcast", _) => return (Stub::Success, json!(null)),
        // Model/provider facades resolve through ProviderStore and `oauth` resolves
        // through OAuthManager in web.rs before reaching this stub table.
        ("onboarding-record", "shouldOnboard" | "claimAnonymousRecord") => json!(null),
        ("onboarding-record", "getLatestEntry") => json!(null),
        ("marketing-touch", "query") => json!(null),
        ("coding-plan-subscription", _) => json!(null),
        ("client-config", "get" | "getAll") => json!({}),
        ("client-config", "getSnapshot") => json!({
            "pluginStoreOrder": null,
            "zsrcUrl": null,
            "uiPluginRecommendations": [],
            "draftModelMigration": null,
        }),
        ("client-scenes", "list") => json!({ "code": 0, "msg": "ok", "data": [] }),
        ("system", "getPlatform" | "platform") => json!(host_platform()),
        ("system", "info") => json!({
            "homedir": host_homedir(),
            "platform": host_platform(),
        }),
        ("highspeed-card", "getCurrentOwnerKey" | "getSnapshot" | "prepareTurn") => json!(null),
        ("gen-ui", "listState") => json!([]),
        ("bots", "getBotStates") => json!([]),
        ("credential", "inspectStore") => json!({ "status": "ok" }),
        ("settings-sync", "getFirstRunPromptState") => json!({ "handled": true }),
        ("settings-sync", "markFirstRunPromptHandled") => json!({ "handled": true }),
        ("file", "ensureConversationWorkspace") => json!({ "ok": true }),
        ("off-peak-task", "list") => json!([]),
        // Unknown calls: log and fail fast (client shows the error in its own
        // surfaces instead of hanging on a 1s unknown-channel timeout).
        _ => {
            log_unknown(channel, method, Some(&arg), false);
            return (Stub::Error, Value::Null);
        }
    };
    (Stub::Success, data)
}
