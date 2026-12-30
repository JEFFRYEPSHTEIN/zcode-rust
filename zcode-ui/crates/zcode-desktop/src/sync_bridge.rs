use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, options, post},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tao::event_loop::EventLoopProxy;

pub(crate) const SYNC_BRIDGE_PORT: u16 = 41740;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BookmarkItem {
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CookieInput {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, alias = "httpOnly")]
    pub http_only: bool,
    #[serde(default, alias = "expirationDate")]
    pub expires: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CutoutRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default)]
    pub radius: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub(crate) enum PlanetIpcCommand {
    Sync {
        planet_open: bool,
        visible: bool,
        #[serde(default)]
        glass: bool,
        #[serde(default)]
        x: f64,
        #[serde(default)]
        y: f64,
        #[serde(default)]
        width: f64,
        #[serde(default)]
        height: f64,
        #[serde(default)]
        stage_x: Option<f64>,
        #[serde(default)]
        stage_y: Option<f64>,
        #[serde(default)]
        stage_width: Option<f64>,
        #[serde(default)]
        stage_height: Option<f64>,
        #[serde(default)]
        tab_id: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        cutouts: Vec<CutoutRect>,
    },
    CaptureGlassFrame,
    ClearGlassCache,
    ShutdownPlanet,
    Navigate {
        tab_id: String,
        url: String,
    },
    NewTab {
        tab_id: String,
        url: String,
    },
    ActivateTab {
        tab_id: String,
        #[serde(default)]
        url: Option<String>,
    },
    CloseTab {
        tab_id: String,
    },
    SetTabMute {
        tab_id: String,
        muted: bool,
    },
    Nav {
        tab_id: String,
        action: String,
    },
    ImportCookies {
        cookies: Vec<CookieInput>,
    },
    PickFolders { id: u32, multiple: bool },
    SetZoom { factor: f64 },
    WindowMinimize,
    WindowMaximize,
    WindowClose,
    WindowDrag,
}

#[derive(Debug, Clone)]
pub(crate) enum DesktopEvent {
    Ipc(PlanetIpcCommand),
    ChildMeta {
        tab_id: String,
        url: Option<String>,
        title: Option<String>,
    },
    ChildAudio {
        tab_id: String,
        playing_audio: bool,
        muted: bool,
    },
    OpenInSameTab {
        tab_id: String,
        url: String,
    },
    BookmarksUpdated(Vec<BookmarkItem>),
    GlassFrameReady {
        changed: bool,
        seq: u64,
    },
    SuspendResult {
        tab_id: String,
        ticket: u64,
        success: bool,
    },
    ToggleGlass,
}

#[derive(Default)]
pub(crate) struct GlassFrameCache {
    pub bytes: axum::body::Bytes,
    pub hash: u64,
    pub seq: u64,
}

#[derive(Clone)]
pub(crate) struct SyncBridgeState {
    pub proxy: EventLoopProxy<DesktopEvent>,
    pub bookmarks_path: PathBuf,
    pub log_path: PathBuf,
    pub glass_cache: Arc<Mutex<GlassFrameCache>>,
}

#[derive(Deserialize)]
struct SyncCookiesBody {
    cookies: Vec<CookieInput>,
}

#[derive(Deserialize)]
struct SyncBookmarksBody {
    bookmarks: Vec<BookmarkItem>,
}

pub(crate) fn log_line(log_path: &Path, msg: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{msg}");
    }
}

fn with_cors(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type"),
    );
    resp
}

fn load_bookmarks_from_disk(path: &Path) -> Vec<BookmarkItem> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_bookmarks_to_disk(path: &Path, items: &[BookmarkItem]) {
    if let Ok(bytes) = serde_json::to_vec_pretty(items) {
        let _ = fs::write(path, bytes);
    }
}

async fn bridge_preflight() -> Response {
    with_cors(StatusCode::NO_CONTENT.into_response())
}

async fn bridge_health() -> Response {
    with_cors(Json(serde_json::json!({ "ok": true, "app": "zcode-desktop" })).into_response())
}

async fn bridge_get_bookmarks(State(st): State<Arc<SyncBridgeState>>) -> Response {
    let bookmarks = load_bookmarks_from_disk(&st.bookmarks_path);
    with_cors(Json(serde_json::json!({ "ok": true, "bookmarks": bookmarks })).into_response())
}

async fn bridge_glass_frame(State(st): State<Arc<SyncBridgeState>>) -> Response {
    let bytes = st
        .glass_cache
        .lock()
        .map(|g| g.bytes.clone())
        .unwrap_or_default();
    if bytes.is_empty() {
        return with_cors(StatusCode::NO_CONTENT.into_response());
    }
    let mut resp = Response::new(axum::body::Body::from(bytes));
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    with_cors(resp)
}

async fn bridge_sync_cookies(
    State(st): State<Arc<SyncBridgeState>>,
    Json(body): Json<SyncCookiesBody>,
) -> Response {
    let accepted = body.cookies.len();
    log_line(
        &st.log_path,
        &format!("[chrome-ext] received {accepted} cookies via 127.0.0.1:{SYNC_BRIDGE_PORT}"),
    );
    let _ = st
        .proxy
        .send_event(DesktopEvent::Ipc(PlanetIpcCommand::ImportCookies {
            cookies: body.cookies,
        }));
    with_cors(Json(serde_json::json!({ "ok": true, "accepted": accepted })).into_response())
}

async fn bridge_sync_bookmarks(
    State(st): State<Arc<SyncBridgeState>>,
    Json(body): Json<SyncBookmarksBody>,
) -> Response {
    let cleaned: Vec<BookmarkItem> = body
        .bookmarks
        .into_iter()
        .filter(|b| !b.url.trim().is_empty())
        .take(50)
        .collect();
    let count = cleaned.len();
    save_bookmarks_to_disk(&st.bookmarks_path, &cleaned);
    log_line(&st.log_path, &format!("[chrome-ext] synced {count} bookmarks"));
    let _ = st
        .proxy
        .send_event(DesktopEvent::BookmarksUpdated(cleaned));
    with_cors(Json(serde_json::json!({ "ok": true, "count": count })).into_response())
}

pub(crate) fn spawn_chrome_sync_bridge(state: SyncBridgeState) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            let shared = Arc::new(state);
            let router = Router::new()
                .route("/health", get(bridge_health).options(bridge_preflight))
                .route(
                    "/bookmarks",
                    get(bridge_get_bookmarks).options(bridge_preflight),
                )
                .route(
                    "/glass-frame",
                    get(bridge_glass_frame).options(bridge_preflight),
                )
                .route(
                    "/sync-cookies",
                    post(bridge_sync_cookies).options(bridge_preflight),
                )
                .route(
                    "/sync-bookmarks",
                    post(bridge_sync_bookmarks).options(bridge_preflight),
                )
                .route("/{*any}", options(bridge_preflight))
                .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
                .with_state(shared.clone());

            match tokio::net::TcpListener::bind(("127.0.0.1", SYNC_BRIDGE_PORT)).await {
                Ok(listener) => {
                    log_line(
                        &shared.log_path,
                        &format!("[bridge] Chrome sync listening on http://127.0.0.1:{SYNC_BRIDGE_PORT}"),
                    );
                    let _ = axum::serve(listener, router).await;
                }
                Err(e) => {
                    log_line(
                        &shared.log_path,
                        &format!("[bridge err] failed to bind 127.0.0.1:{SYNC_BRIDGE_PORT}: {e}"),
                    );
                }
            }
        });
    });
}
