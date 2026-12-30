//! HTTP endpoints for `/api/browser/*` (agent CDP automation) and
//! `/api/planet/*` (headless Chromium fallback for non-desktop / web mode).

use crate::app::App;
use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use std::fs;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/browser/status", get(api_browser_status))
        .route("/api/browser/navigate", post(api_browser_navigate))
        .route("/api/browser/click", post(api_browser_click))
        .route("/api/browser/type", post(api_browser_type))
        .route("/api/browser/screenshot", get(api_browser_screenshot_live))
        .route(
            "/api/browser/screenshot/{name}",
            get(api_browser_screenshot_file),
        )
        .route("/api/browser/close", post(api_browser_close))
        // Planet Mode (embedded persistent-cookie Chromium tabs + live frame + interactive input)
        .route("/api/planet/state", get(api_planet_state))
        .route("/api/planet/frame", get(api_planet_frame))
        .route("/api/planet/navigate", post(api_planet_navigate))
        .route("/api/planet/nav", post(api_planet_nav))
        .route("/api/planet/tabs/new", post(api_planet_new_tab))
        .route("/api/planet/tabs/activate", post(api_planet_activate_tab))
        .route("/api/planet/tabs/close", post(api_planet_close_tab))
        .route("/api/planet/input", post(api_planet_input))
        .route("/api/planet/cookies/import", post(api_planet_import_cookies))
}

async fn api_browser_status(State(app): State<App>) -> Response {
    let status = app.runtime.browser().status().await;
    Json(status).into_response()
}

#[derive(Deserialize)]
struct BrowserNavInput {
    url: String,
}

async fn api_browser_navigate(
    State(app): State<App>,
    Json(input): Json<BrowserNavInput>,
) -> Response {
    match app.runtime.browser().navigate(&input.url).await {
        Ok(snap) => Json(serde_json::json!({ "ok": true, "snapshot": snap })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct BrowserClickInput {
    selector: String,
}

async fn api_browser_click(
    State(app): State<App>,
    Json(input): Json<BrowserClickInput>,
) -> Response {
    match app.runtime.browser().click(&input.selector).await {
        Ok(result) => Json(serde_json::json!({ "ok": true, "result": result })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct BrowserTypeInput {
    selector: String,
    text: String,
}

async fn api_browser_type(
    State(app): State<App>,
    Json(input): Json<BrowserTypeInput>,
) -> Response {
    match app
        .runtime
        .browser()
        .type_text(&input.selector, &input.text)
        .await
    {
        Ok(result) => Json(serde_json::json!({ "ok": true, "result": result })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_browser_screenshot_live(State(app): State<App>) -> Response {
    match app.runtime.browser().screenshot_png().await {
        Ok(png) => ([(header::CONTENT_TYPE, "image/png")], png).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_browser_screenshot_file(
    State(app): State<App>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    if !name.ends_with(".png")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let path = app.state_dir.join("screenshots").join(&name);
    match fs::read(&path) {
        Ok(png) => ([(header::CONTENT_TYPE, "image/png")], png).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn api_browser_close(State(app): State<App>) -> Response {
    app.runtime.browser().close().await;
    Json(serde_json::json!({ "ok": true })).into_response()
}

// ---------------------------------------------------------------------------
// Planet Mode API (persistent-profile Chromium tabs, input, cookies, live frames)
// ---------------------------------------------------------------------------

async fn api_planet_state(State(app): State<App>) -> Response {
    let browser = app.runtime.browser();
    let status = browser.status().await;
    let tabs = browser.list_tabs().await.unwrap_or_default();
    let cookies = browser.cookie_count().await.unwrap_or(0);
    let profile_dir = browser
        .profile_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    Json(serde_json::json!({
        "ok": true,
        "status": status,
        "tabs": tabs,
        "cookieCount": cookies,
        "profileDir": profile_dir,
    }))
    .into_response()
}

async fn api_planet_frame(State(app): State<App>) -> Response {
    match app.runtime.browser().screenshot_jpeg(74).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PlanetUrlInput {
    url: String,
}

async fn api_planet_navigate(
    State(app): State<App>,
    Json(input): Json<PlanetUrlInput>,
) -> Response {
    let url = input.url.trim();
    let normalized =
        if url.starts_with("http://") || url.starts_with("https://") || url == "about:blank" {
            url.to_string()
        } else if url.contains('.') && !url.contains(' ') {
            format!("https://{url}")
        } else {
            format!("https://www.google.com/search?q={}", url.replace(' ', "+"))
        };
    match app.runtime.browser().navigate(&normalized).await {
        Ok(snap) => {
            let tabs = app.runtime.browser().list_tabs().await.unwrap_or_default();
            Json(serde_json::json!({ "ok": true, "snapshot": snap, "tabs": tabs })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PlanetNavAction {
    action: String,
}

async fn api_planet_nav(
    State(app): State<App>,
    Json(input): Json<PlanetNavAction>,
) -> Response {
    let res = match input.action.as_str() {
        "back" => app.runtime.browser().go_back().await,
        "forward" => app.runtime.browser().go_forward().await,
        _ => app.runtime.browser().reload().await,
    };
    match res {
        Ok(snap) => Json(serde_json::json!({ "ok": true, "snapshot": snap })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_planet_new_tab(
    State(app): State<App>,
    Json(input): Json<PlanetUrlInput>,
) -> Response {
    const MAX_LIVE_PLANET_TABS: usize = 6;
    if let Ok(existing) = app.runtime.browser().list_tabs().await
        && existing.len() >= MAX_LIVE_PLANET_TABS
    {
        let excess = existing.len() + 1 - MAX_LIVE_PLANET_TABS;
        for stale in existing.iter().filter(|t| !t.active).take(excess) {
            let _ = app.runtime.browser().close_tab(&stale.target_id).await;
        }
    }
    match app.runtime.browser().new_tab(&input.url).await {
        Ok(tab) => {
            let tabs = app.runtime.browser().list_tabs().await.unwrap_or_default();
            Json(serde_json::json!({ "ok": true, "tab": tab, "tabs": tabs })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PlanetTabIdInput {
    target_id: String,
}

async fn api_planet_activate_tab(
    State(app): State<App>,
    Json(input): Json<PlanetTabIdInput>,
) -> Response {
    match app.runtime.browser().activate_tab(&input.target_id).await {
        Ok(tab) => {
            let tabs = app.runtime.browser().list_tabs().await.unwrap_or_default();
            Json(serde_json::json!({ "ok": true, "tab": tab, "tabs": tabs })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_planet_close_tab(
    State(app): State<App>,
    Json(input): Json<PlanetTabIdInput>,
) -> Response {
    match app.runtime.browser().close_tab(&input.target_id).await {
        Ok(tabs) => Json(serde_json::json!({ "ok": true, "tabs": tabs })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PlanetInputPayload {
    kind: String,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    button: String,
    #[serde(default)]
    delta_x: f64,
    #[serde(default)]
    delta_y: f64,
    #[serde(default)]
    key: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
}

async fn api_planet_input(
    State(app): State<App>,
    Json(input): Json<PlanetInputPayload>,
) -> Response {
    let browser = app.runtime.browser();
    let res = match input.kind.as_str() {
        "click" => browser.click_point(input.x, input.y, &input.button).await,
        "wheel" => {
            browser
                .scroll_wheel(input.x, input.y, input.delta_x, input.delta_y)
                .await
        }
        "key" => browser.send_key(&input.key).await,
        "text" => browser.send_text(&input.text).await,
        "viewport" => browser.set_viewport(input.width, input.height).await,
        _ => Ok(()),
    };
    match res {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PlanetCookiesInput {
    raw: String,
}

async fn api_planet_import_cookies(
    State(app): State<App>,
    Json(input): Json<PlanetCookiesInput>,
) -> Response {
    match app.runtime.browser().import_cookies_raw(&input.raw).await {
        Ok(imported) => {
            let total = app
                .runtime
                .browser()
                .cookie_count()
                .await
                .unwrap_or(imported);
            Json(serde_json::json!({ "ok": true, "imported": imported, "cookieCount": total }))
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}
