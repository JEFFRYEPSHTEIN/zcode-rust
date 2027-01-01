use crate::{
    planet_idle::{IdleTimer, TabSleep},
    sync_bridge::{
        DesktopEvent, GlassFrameCache, PlanetIpcCommand, SyncBridgeState, log_line,
        spawn_chrome_sync_bridge,
    },
    webview_com::{
        apply_cookies_to_webview, capture_glass_preview, configure_child_audio, get_parent_window,
        notify_parent_position_changed, set_controller_bounds_and_visible, set_parent_window,
        resume_tab, set_tab_memory_level, set_tab_muted, tab_can_suspend, try_suspend_tab,
    },
    window_chrome::{
        BackdropHost, ClipHost, apply_dark_titlebar, make_physical_rect, make_z_icon,
        sync_window_corners,
    },
};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    platform::windows::WindowBuilderExtWindows,
    window::WindowBuilder,
};
use wry::{Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

// Safe WebView2 flags: preserve autoplay, DRM/Widevine (requires component updates & background networking),
// and all media codecs while disabling Edge consumer bloat + spare renderer process and capping disk cache to 64 MB.
const WEBVIEW2_BROWSER_ARGS: &str = "--autoplay-policy=no-user-gesture-required --disk-cache-size=67108864 --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,msEdgeSidebarV2,msEdgeShoppingAssistant,msEdgeWallet,msEdgeCollections,msEdgeVisualSearch,SpareRendererForSitePerProcess";

/// Injected into the main ZCode UI WebView2 so Planet Mode seamlessly uses native
/// 60/120fps child WebView2 instances + a native Chrome-style Bookmarks Bar synced
/// with the ZCode Chrome Sync extension.
const NATIVE_PLANET_BRIDGE_JS: &str = include_str!("js/planet_bridge.js");

/// Injected into every Planet Mode child tab WebView2 (same-tab popups, Alt+G Glass
/// hotkey, edge-to-edge fullscreen/theater video cover CSS).
const CHILD_TAB_INIT_JS: &str = include_str!("js/child_tab_init.js");

struct ChildTab {
    sleep: TabSleep,
    webview: WebView,
    url: String,
    title: String,
    container_hwnd: Option<windows::Win32::Foundation::HWND>,
}

impl ChildTab {
    fn request_suspend(
        &mut self,
        id: &str,
        proxy: &EventLoopProxy<DesktopEvent>,
        serial: &mut u64,
        log_path: &Path,
    ) {
        if self.sleep != TabSleep::Awake || !tab_can_suspend(&self.webview) {
            return;
        }
        // Never reset this serial on ShutdownPlanet. Tab IDs can be reused.
        *serial += 1;
        match try_suspend_tab(&self.webview, proxy.clone(), id.to_owned(), *serial) {
            Ok(()) => self.sleep = TabSleep::Pending(*serial),
            Err(err) => log_line(log_path, &format!("[idle] TrySuspend {id}: {err}")),
        }
    }

    fn resume(&mut self, log_path: &Path) {
        if let Err(err) = resume_tab(&self.webview) {
            log_line(log_path, &format!("[idle] Resume: {err}"));
        }
    }

    fn wake(&mut self, log_path: &Path) {
        if self.sleep.wake() {
            self.resume(log_path);
        }
    }
}

fn make_child_tab(webview: WebView, url: String) -> ChildTab {
    let container_hwnd = get_parent_window(&webview);
    ChildTab {
        sleep: TabSleep::default(),
        webview,
        url,
        title: String::new(),
        container_hwnd,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_tabs_state(
    child_tabs: &HashMap<String, ChildTab>,
    active_tab_id: &str,
    is_visible: bool,
    is_glass: bool,
    current_bounds: Rect,
    current_stage_size: (i32, i32),
    glass_stage_rect: (i32, i32, i32, i32),
    backdrop_hwnd: windows::Win32::Foundation::HWND,
    log_path: &Path,
    focus_active: bool,
) {
    let gw = glass_stage_rect.2.max(80);
    let gh = glass_stage_rect.3.max(80);
    let glass_inner = make_physical_rect(0, 0, gw, gh);
    for (tid, tab) in child_tabs {
        if is_visible && tid == active_tab_id {
            if let Some(orig) = tab.container_hwnd
                && let Err(e) = set_parent_window(&tab.webview, orig)
            {
                log_line(log_path, &format!("[glass err] restore parent tab={tid}: {e}"));
            }
            let _ = tab.webview.set_bounds(current_bounds);
            let _ = tab.webview.set_visible(true);
            set_controller_bounds_and_visible(
                &tab.webview,
                current_stage_size.0,
                current_stage_size.1,
                true,
            );
            set_tab_memory_level(&tab.webview, false);
            if focus_active {
                let _ = tab.webview.focus();
            }
        } else if is_glass && tid == active_tab_id {
            match set_parent_window(&tab.webview, backdrop_hwnd) {
                Ok(true) => {
                    log_line(
                        log_path,
                        &format!("[glass] reparented tab={tid} -> BackdropHost ({gw}x{gh})"),
                    );
                }
                Ok(false) => {}
                Err(e) => {
                    log_line(log_path, &format!("[glass err] attach parent tab={tid}: {e}"));
                }
            }
            let _ = tab.webview.set_bounds(glass_inner);
            let _ = tab.webview.set_visible(true);
            set_controller_bounds_and_visible(&tab.webview, gw, gh, true);
            set_tab_memory_level(&tab.webview, false);
        } else {
            let _ = tab.webview.set_visible(false);
            if let Some(orig) = tab.container_hwnd {
                let _ = set_parent_window(&tab.webview, orig);
            }
            set_tab_memory_level(&tab.webview, true);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_child_webview(
    clip_host: &ClipHost,
    planet_ctx: &mut WebContext,
    proxy: EventLoopProxy<DesktopEvent>,
    log_path: PathBuf,
    tab_id: String,
    url: &str,
    bounds: Rect,
    visible: bool,
    initial_muted: bool,
) -> Result<WebView, wry::Error> {
    let audio_proxy = proxy.clone();
    let audio_tid = tab_id.clone();
    let nav_proxy = proxy.clone();
    let nav_tid = tab_id.clone();
    let nav_log = log_path.clone();
    let title_proxy = proxy.clone();
    let title_tid = tab_id.clone();
    let ipc_proxy = proxy.clone();
    let popup_proxy = proxy;
    let popup_tid = tab_id;
    let popup_log = log_path;

    WebViewBuilder::new_with_web_context(planet_ctx)
        .with_additional_browser_args(WEBVIEW2_BROWSER_ARGS)
        .with_url(url)
        .with_bounds(bounds)
        .with_visible(visible)
        .with_background_color((22, 22, 22, 255))
        .with_autoplay(true)
        .with_clipboard(true)
        .with_hotkeys_zoom(true)
        .with_initialization_script(CHILD_TAB_INIT_JS)
        .with_ipc_handler(move |req| {
            if req.body() == "toggleGlass" {
                let _ = ipc_proxy.send_event(DesktopEvent::ToggleGlass);
            }
        })
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |next_url| {
            log_line(&nav_log, &format!("[nav] tab={nav_tid} url={next_url}"));
            let _ = nav_proxy.send_event(DesktopEvent::ChildMeta {
                tab_id: nav_tid.clone(),
                url: Some(next_url),
                title: None,
            });
            true
        })
        .with_document_title_changed_handler(move |next_title| {
            let _ = title_proxy.send_event(DesktopEvent::ChildMeta {
                tab_id: title_tid.clone(),
                url: None,
                title: Some(next_title),
            });
        })
        .with_new_window_req_handler(move |popup_url| {
            log_line(
                &popup_log,
                &format!("[popup->same-tab] tab={popup_tid} url={popup_url}"),
            );
            let _ = popup_proxy.send_event(DesktopEvent::OpenInSameTab {
                tab_id: popup_tid.clone(),
                url: popup_url,
            });
            false
        })
        .build_as_child(clip_host)
        .inspect(|wv| configure_child_audio(wv, audio_proxy, audio_tid, initial_muted))
}

pub fn run_native_window(url: &str, state_dir: &Path) -> io::Result<()> {
    // Single shared WebView2 profile for both UI and Planet tabs:
    // eliminates duplicate browser/GPU/utility processes (~400 MB RAM saved)
    // and keeps all synced Chrome cookies intact while origins remain isolated.
    let shared_profile = state_dir.join("planet-webview2");
    let log_path = state_dir.join("native-planet.log");
    let bookmarks_path = state_dir.join("planet_bookmarks.json");
    let _ = fs::create_dir_all(&shared_profile);
    let _ = fs::write(&log_path, "=== ZCode Native Planet WebView2 started ===\n");

    let event_loop = EventLoopBuilder::<DesktopEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let glass_cache = Arc::new(Mutex::new(GlassFrameCache::default()));
    spawn_chrome_sync_bridge(SyncBridgeState {
        proxy: proxy.clone(),
        bookmarks_path,
        log_path: log_path.clone(),
        glass_cache: glass_cache.clone(),
    });

    let mut builder = WindowBuilder::new()
        .with_title("ZCode")
        .with_decorations(false)
        .with_transparent(true)
        .with_no_redirection_bitmap(true)
        .with_resizable(true)
        .with_inner_size(LogicalSize::new(1440.0, 900.0))
        .with_min_inner_size(LogicalSize::new(960.0, 640.0));
    if let Some(icon) = make_z_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = builder
        .build(&event_loop)
        .map_err(|e| io::Error::other(format!("Failed to create native window: {e}")))?;

    apply_dark_titlebar(&window);

    let mut planet_ctx = WebContext::new(Some(shared_profile));

    let ipc_proxy = proxy.clone();
    let ui_origin = url.trim_end_matches('/').to_owned();
    let picker_origin = ui_origin.clone();
    let main_webview = WebViewBuilder::new_with_web_context(&mut planet_ctx)
        .with_additional_browser_args(WEBVIEW2_BROWSER_ARGS)
        .with_url(url)
        .with_transparent(true)
        .with_initialization_script(NATIVE_PLANET_BRIDGE_JS)
        .with_ipc_handler(move |req| {
            if let Ok(cmd) = serde_json::from_str::<PlanetIpcCommand>(req.body()) {
                if matches!(cmd, PlanetIpcCommand::PickFolders { .. })
                    && (req.uri().scheme_str() != Some("http")
                        || req.uri().authority().map(|a| a.as_str()) != picker_origin.strip_prefix("http://"))
                {
                    return;
                }
                let _ = ipc_proxy.send_event(DesktopEvent::Ipc(cmd));
            }
        })
        .with_devtools(cfg!(debug_assertions))
        .build(&window)
        .map_err(|e| io::Error::other(format!("Failed to initialize WebView2: {e}")))?;

    let backdrop_host = BackdropHost::new()?;
    let clip_host = ClipHost::new(&window)?;
    crate::start_menu::register_on_first_launch();

    let mut child_tabs: HashMap<String, ChildTab> = HashMap::new();
    let mut muted_tabs: HashMap<String, bool> = HashMap::new();
    let mut active_tab_id = String::from("wv-1");
    let mut idle = IdleTimer::default();
    let mut suspend_serial = 0;
    let mut planet_open = false;
    let mut is_visible = false;
    let mut is_glass = false;
    let mut prev_glass = false;
    let mut ui_zoom: f64 = 1.0;
    let mut glass_stage_rect: (i32, i32, i32, i32) = (0, 40, 1280, 760);
    let mut current_stage_size: (i32, i32) = (1280, 730);
    let mut current_bounds = make_physical_rect(0, 0, 1280, 730);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                child_tabs.clear();
                clip_host.set_visible(false);
                backdrop_host.hide();
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Moved(_) | WindowEvent::Resized(_) | WindowEvent::Focused(_),
                ..
            } => {
                sync_window_corners(&window);
                if is_glass {
                    if window.is_minimized() {
                        backdrop_host.hide();
                    } else {
                        let (sx, sy, sw, sh) = glass_stage_rect;
                        let _ = backdrop_host.show_behind(&window, sx, sy, sw, sh);
                        if let Some(tab) = child_tabs.get(&active_tab_id) {
                            notify_parent_position_changed(&tab.webview);
                        }
                    }
                }
            }
            Event::UserEvent(DesktopEvent::GlassFrameReady { changed, seq }) => {
                let js = format!(
                    "window.__zcodeNativeGlassReady && window.__zcodeNativeGlassReady({changed}, {seq});"
                );
                let _ = main_webview.evaluate_script(&js);
            }
            Event::UserEvent(DesktopEvent::ToggleGlass) => {
                let _ = main_webview.focus();
                let _ = main_webview.evaluate_script(
                    r#"(() => { const b = document.querySelector('[data-testid="planet-glass-toggle"]'); if (b instanceof HTMLElement) b.click(); })();"#,
                );
            }
            Event::UserEvent(DesktopEvent::BookmarksUpdated(items)) => {
                if let Ok(payload) = serde_json::to_string(&items) {
                    let js = format!(
                        "window.__zcodeNativePlanetOnBookmarks && window.__zcodeNativePlanetOnBookmarks({payload});"
                    );
                    let _ = main_webview.evaluate_script(&js);
                }
            }
            Event::UserEvent(DesktopEvent::ChildMeta { tab_id, url, title }) => {
                if let Some(tab) = child_tabs.get_mut(&tab_id) {
                    if let Some(u) = &url {
                        tab.url = u.clone();
                    }
                    if let Some(t) = &title {
                        tab.title = t.clone();
                    }
                }
                let payload = serde_json::json!({
                    "tabId": tab_id,
                    "url": url,
                    "title": title,
                });
                let js = format!(
                    "window.__zcodeNativePlanetOnMeta && window.__zcodeNativePlanetOnMeta({payload});"
                );
                let _ = main_webview.evaluate_script(&js);
            }
            Event::MainEventsCleared => {
                if idle.expire(Instant::now()) {
                    for (id, tab) in &mut child_tabs {
                        tab.request_suspend(id, &proxy, &mut suspend_serial, &log_path);
                    }
                }
            }
            Event::UserEvent(DesktopEvent::SuspendResult { tab_id, ticket, success }) => {
                if let Some(tab) = child_tabs.get_mut(&tab_id) {
                    let still_idle = matches!(idle, IdleTimer::Elapsed)
                        && tab_can_suspend(&tab.webview);
                    if tab.sleep.complete(ticket, success, still_idle) {
                        tab.resume(&log_path);
                    }
                }
            }
            Event::UserEvent(DesktopEvent::ChildAudio {
                tab_id,
                playing_audio,
                muted,
            }) => {
                if let Some(tab) = child_tabs.get_mut(&tab_id) {
                    if playing_audio {
                        tab.wake(&log_path);
                    } else if matches!(idle, IdleTimer::Elapsed) {
                        tab.request_suspend(&tab_id, &proxy, &mut suspend_serial, &log_path);
                    }
                }
                muted_tabs.insert(tab_id.clone(), muted);
                let payload = serde_json::json!({
                    "tabId": tab_id,
                    "playingAudio": playing_audio,
                    "muted": muted,
                });
                let js = format!(
                    "window.__zcodeNativePlanetOnAudio && window.__zcodeNativePlanetOnAudio({payload});"
                );
                let _ = main_webview.evaluate_script(&js);
            }
            Event::UserEvent(DesktopEvent::OpenInSameTab { tab_id, url }) => {
                if let Some(tab) = child_tabs.get_mut(&tab_id) {
                    tab.url = url.clone();
                    let _ = tab.webview.load_url(&url);
                }
            }
            Event::UserEvent(DesktopEvent::Ipc(cmd)) => match cmd {
                PlanetIpcCommand::Sync {
                    planet_open: open,
                    visible,
                    glass,
                    x,
                    y,
                    width,
                    height,
                    stage_x,
                    stage_y,
                    stage_width,
                    stage_height,
                    tab_id,
                    url,
                    cutouts,
                } => {
                    let scale = window.scale_factor() * ui_zoom;
                    planet_open = open || visible || glass;
                    if planet_open {
                        for tab in child_tabs.values_mut() {
                            tab.wake(&log_path);
                        }
                    }
                    is_visible = visible;
                    is_glass = glass && !visible;
                    let st_x = stage_x.unwrap_or(x);
                    let st_y = stage_y.unwrap_or(y);
                    let st_w = stage_width.unwrap_or(width).max(80.0);
                    let st_h = stage_height.unwrap_or(height).max(80.0);

                    let phys_clip_x = (x * scale).round() as i32;
                    let phys_clip_y = (y * scale).round() as i32;
                    let phys_clip_w = (width * scale).round() as i32;
                    let phys_clip_h = (height * scale).round() as i32;
                    let phys_stage_x = (st_x * scale).round() as i32;
                    let phys_stage_y = (st_y * scale).round() as i32;
                    let phys_stage_w = (st_w * scale).round() as i32;
                    let phys_stage_h = (st_h * scale).round() as i32;

                    if visible && phys_clip_w >= 24 && phys_clip_h >= 40 {
                        backdrop_host.hide();
                        let inner_x = phys_stage_x - phys_clip_x;
                        let inner_y = phys_stage_y - phys_clip_y;
                        current_stage_size = (phys_stage_w.max(80), phys_stage_h.max(80));
                        current_bounds = make_physical_rect(
                            inner_x,
                            inner_y,
                            current_stage_size.0,
                            current_stage_size.1,
                        );
                        clip_host.set_rect_and_visible(
                            phys_clip_x,
                            phys_clip_y,
                            phys_clip_w,
                            phys_clip_h,
                            true,
                        );
                        let phys_cutouts: Vec<(i32, i32, i32, i32, i32)> = cutouts
                            .iter()
                            .filter_map(|c| {
                                let x1 = ((c.x - x) * scale).floor() as i32;
                                let y1 = ((c.y - y) * scale).floor() as i32;
                                let x2 = (((c.x + c.width) - x) * scale).ceil() as i32;
                                let y2 = (((c.y + c.height) - y) * scale).ceil() as i32;
                                let cx1 = x1.clamp(0, phys_clip_w);
                                let cy1 = y1.clamp(0, phys_clip_h);
                                let cx2 = x2.clamp(0, phys_clip_w);
                                let cy2 = y2.clamp(0, phys_clip_h);
                                if cx2 - cx1 >= 4 && cy2 - cy1 >= 4 {
                                    let dia = (c.radius.clamp(0.0, 24.0) * 2.0 * scale).round() as i32;
                                    Some((cx1, cy1, cx2, cy2, dia))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        clip_host.set_cutouts(phys_clip_w, phys_clip_h, &phys_cutouts);
                        if prev_glass {
                            log_line(&log_path, "[glass] exited -> Planet Mode visible");
                        }
                    } else if is_glass {
                        // Native DWM Transparent Glass: keep ClipHost on main window (hidden) and
                        // attach active tab controller directly to BackdropHost via SetParentWindow.
                        let gw = phys_stage_w.max(80);
                        let gh = phys_stage_h.max(80);
                        glass_stage_rect = (phys_stage_x, phys_stage_y, gw, gh);
                        clip_host.set_cutouts(1, 1, &[]);
                        clip_host.set_visible(false);
                        if window.is_minimized() {
                            backdrop_host.hide();
                        } else {
                            let (bx, by, bw, bh) =
                                backdrop_host.show_behind(&window, phys_stage_x, phys_stage_y, gw, gh);
                            if !prev_glass {
                                log_line(
                                    &log_path,
                                    &format!(
                                        "[glass] entered maximized={} scale={scale:.2} client=({phys_stage_x},{phys_stage_y},{gw}x{gh}) screen=({bx},{by},{bw}x{bh})",
                                        window.is_maximized()
                                    ),
                                );
                            }
                        }
                    } else {
                        clip_host.set_cutouts(1, 1, &[]);
                        clip_host.set_visible(false);
                        backdrop_host.hide();
                        if prev_glass {
                            log_line(&log_path, "[glass] exited -> hidden");
                        }
                    }
                    prev_glass = is_glass;

                    if let Some(tid) = tab_id {
                        active_tab_id = tid;
                    }
                    let glass_inner = make_physical_rect(
                        0,
                        0,
                        glass_stage_rect.2.max(80),
                        glass_stage_rect.3.max(80),
                    );
                    if (is_visible || is_glass) && !child_tabs.contains_key(&active_tab_id) {
                        let target_url =
                            url.unwrap_or_else(|| "https://www.google.com/".to_string());
                        let initial_muted = muted_tabs.get(&active_tab_id).copied().unwrap_or(false);
                        let init_bounds = if is_glass {
                            glass_inner
                        } else {
                            current_bounds
                        };
                        match build_child_webview(
                            &clip_host,
                            &mut planet_ctx,
                            proxy.clone(),
                            log_path.clone(),
                            active_tab_id.clone(),
                            &target_url,
                            init_bounds,
                            true,
                            initial_muted,
                        ) {
                            Ok(wv) => {
                                child_tabs.insert(
                                    active_tab_id.clone(),
                                    make_child_tab(wv, target_url),
                                );
                            }
                            Err(e) => {
                                log_line(&log_path, &format!("[err] build_child_webview: {e}"));
                            }
                        }
                    }
                    apply_tabs_state(
                        &child_tabs,
                        &active_tab_id,
                        is_visible,
                        is_glass,
                        current_bounds,
                        current_stage_size,
                        glass_stage_rect,
                        backdrop_host.hwnd(),
                        &log_path,
                        false,
                    );
                }
                PlanetIpcCommand::CaptureGlassFrame => {
                    if window.is_minimized() {
                        // 0% CPU when minimized: skip CapturePreview cleanly.
                        let _ = proxy.send_event(DesktopEvent::GlassFrameReady {
                            changed: false,
                            seq: 0,
                        });
                    } else if let Some(tab) = child_tabs.get(&active_tab_id) {
                        capture_glass_preview(&tab.webview, glass_cache.clone(), proxy.clone());
                    }
                }
                PlanetIpcCommand::ClearGlassCache => {
                    if let Ok(mut guard) = glass_cache.lock() {
                        guard.bytes = axum::body::Bytes::new();
                        guard.hash = 0;
                    }
                }
                PlanetIpcCommand::Navigate { tab_id, url } => {
                    log_line(&log_path, &format!("[ipc navigate] tab={tab_id} url={url}"));
                    active_tab_id = tab_id.clone();
                    if let Some(tab) = child_tabs.get_mut(&tab_id) {
                        tab.url = url.clone();
                        let _ = tab.webview.load_url(&url);
                    } else if let Ok(wv) = build_child_webview(
                        &clip_host,
                        &mut planet_ctx,
                        proxy.clone(),
                        log_path.clone(),
                        tab_id.clone(),
                        &url,
                        if is_glass {
                            make_physical_rect(
                                0,
                                0,
                                glass_stage_rect.2.max(80),
                                glass_stage_rect.3.max(80),
                            )
                        } else {
                            current_bounds
                        },
                        is_visible || is_glass,
                        muted_tabs.get(&tab_id).copied().unwrap_or(false),
                    ) {
                        child_tabs.insert(tab_id, make_child_tab(wv, url));
                    }
                    apply_tabs_state(
                        &child_tabs,
                        &active_tab_id,
                        is_visible,
                        is_glass,
                        current_bounds,
                        current_stage_size,
                        glass_stage_rect,
                        backdrop_host.hwnd(),
                        &log_path,
                        !is_glass,
                    );
                }
                PlanetIpcCommand::NewTab { tab_id, url } => {
                    log_line(&log_path, &format!("[ipc newTab] tab={tab_id} url={url}"));
                    active_tab_id = tab_id.clone();
                    if let Ok(wv) = build_child_webview(
                        &clip_host,
                        &mut planet_ctx,
                        proxy.clone(),
                        log_path.clone(),
                        tab_id.clone(),
                        &url,
                        if is_glass {
                            make_physical_rect(
                                0,
                                0,
                                glass_stage_rect.2.max(80),
                                glass_stage_rect.3.max(80),
                            )
                        } else {
                            current_bounds
                        },
                        is_visible || is_glass,
                        muted_tabs.get(&tab_id).copied().unwrap_or(false),
                    ) {
                        child_tabs.insert(tab_id, make_child_tab(wv, url));
                    }
                    apply_tabs_state(
                        &child_tabs,
                        &active_tab_id,
                        is_visible,
                        is_glass,
                        current_bounds,
                        current_stage_size,
                        glass_stage_rect,
                        backdrop_host.hwnd(),
                        &log_path,
                        true,
                    );
                }
                PlanetIpcCommand::ActivateTab { tab_id, url } => {
                    log_line(&log_path, &format!("[ipc activateTab] tab={tab_id}"));
                    active_tab_id = tab_id.clone();
                    if !child_tabs.contains_key(&tab_id) {
                        let target_url =
                            url.unwrap_or_else(|| "https://www.google.com/".to_string());
                        if let Ok(wv) = build_child_webview(
                            &clip_host,
                            &mut planet_ctx,
                            proxy.clone(),
                            log_path.clone(),
                            tab_id.clone(),
                            &target_url,
                            if is_glass {
                                make_physical_rect(
                                    0,
                                    0,
                                    glass_stage_rect.2.max(80),
                                    glass_stage_rect.3.max(80),
                                )
                            } else {
                                current_bounds
                            },
                            is_visible || is_glass,
                            muted_tabs.get(&tab_id).copied().unwrap_or(false),
                        ) {
                            child_tabs.insert(tab_id, make_child_tab(wv, target_url));
                        }
                    }
                    apply_tabs_state(
                        &child_tabs,
                        &active_tab_id,
                        is_visible,
                        is_glass,
                        current_bounds,
                        current_stage_size,
                        glass_stage_rect,
                        backdrop_host.hwnd(),
                        &log_path,
                        true,
                    );
                }
                PlanetIpcCommand::CloseTab { tab_id } => {
                    log_line(&log_path, &format!("[ipc closeTab] tab={tab_id}"));
                    child_tabs.remove(&tab_id);
                    muted_tabs.remove(&tab_id);
                }
                PlanetIpcCommand::ShutdownPlanet => {
                    planet_open = false;
                    let count = child_tabs.len();
                    log_line(
                        &log_path,
                        &format!("[ipc shutdownPlanet] closing {count} child WebView2 tabs & freeing cache"),
                    );
                    is_visible = false;
                    is_glass = false;
                    prev_glass = false;
                    clip_host.set_cutouts(1, 1, &[]);
                    clip_host.set_visible(false);
                    backdrop_host.hide();
                    for tab in child_tabs.values() {
                        set_tab_muted(&tab.webview, true);
                        let _ = tab.webview.set_visible(false);
                    }
                    child_tabs.clear();
                    muted_tabs.clear();
                    active_tab_id = "wv-1".to_string();
                    if let Ok(mut cache) = glass_cache.lock() {
                        cache.bytes = axum::body::Bytes::new();
                        cache.hash = 0;
                    }
                }
                PlanetIpcCommand::SetTabMute { tab_id, muted } => {
                    log_line(
                        &log_path,
                        &format!("[ipc setTabMute] tab={tab_id} muted={muted}"),
                    );
                    muted_tabs.insert(tab_id.clone(), muted);
                    if let Some(tab) = child_tabs.get(&tab_id) {
                        set_tab_muted(&tab.webview, muted);
                    }
                }
                PlanetIpcCommand::Nav { tab_id, action } => {
                    log_line(&log_path, &format!("[ipc nav] tab={tab_id} action={action}"));
                    if let Some(tab) = child_tabs.get(&tab_id) {
                        let js = match action.as_str() {
                            "back" => "window.history.back();",
                            "forward" => "window.history.forward();",
                            _ => "window.location.reload();",
                        };
                        let _ = tab.webview.evaluate_script(js);
                    }
                }
                PlanetIpcCommand::ImportCookies { cookies } => {
                    if !child_tabs.contains_key(&active_tab_id) {
                        let target_url = "https://www.google.com/".to_string();
                        if let Ok(wv) = build_child_webview(
                            &clip_host,
                            &mut planet_ctx,
                            proxy.clone(),
                            log_path.clone(),
                            active_tab_id.clone(),
                            &target_url,
                            current_bounds,
                            is_visible,
                            muted_tabs.get(&active_tab_id).copied().unwrap_or(false),
                        ) {
                            child_tabs.insert(
                                active_tab_id.clone(),
                                make_child_tab(wv, target_url),
                            );
                        }
                    }
                    if let Some(tab) = child_tabs.get(&active_tab_id) {
                        match apply_cookies_to_webview(&tab.webview, &cookies) {
                            Ok(n) => {
                                log_line(
                                    &log_path,
                                    &format!(
                                        "[cookies] imported {n}/{} cookies into WebView2",
                                        cookies.len()
                                    ),
                                );
                                let _ = tab.webview.evaluate_script("window.location.reload();");
                            }
                            Err(e) => {
                                log_line(&log_path, &format!("[cookies err] {e}"));
                            }
                        }
                    }
                }
                PlanetIpcCommand::PickFolders { id, multiple } => {
                    let result = crate::folder_picker::pick(&window, multiple);
                    if let Err(error) = &result {
                        log_line(&log_path, &format!("[folder picker] {error}"));
                    }
                    let paths = serde_json::json!(result.ok());
                    let origin = serde_json::json!(ui_origin);
                    let _ = main_webview.evaluate_script(&format!(
                        "if(location.origin === {origin}) window.__zcodeFoldersPicked?.({id},{paths});"
                    ));
                }
                PlanetIpcCommand::SetZoom { factor } => {
                    let clamped = if factor.is_finite() {
                        factor.clamp(0.65, 1.75)
                    } else {
                        1.0
                    };
                    ui_zoom = (clamped * 100.0).round() / 100.0;
                    let _ = main_webview.zoom(ui_zoom);
                }
                PlanetIpcCommand::WindowMinimize => {
                    window.set_minimized(true);
                }
                PlanetIpcCommand::WindowMaximize => {
                    window.set_maximized(!window.is_maximized());
                    sync_window_corners(&window);
                }
                PlanetIpcCommand::WindowClose => {
                    child_tabs.clear();
                    backdrop_host.hide();
                    *control_flow = ControlFlow::Exit;
                }
                PlanetIpcCommand::WindowDrag => {
                    let _ = window.drag_window();
                }
            },
            _ => {}
        }
        // Tao wakes at the deadline even while minimized. No timer thread or polling.
        idle.update(!planet_open && !child_tabs.is_empty(), Instant::now());
        if let Some(deadline) = idle.deadline() {
            *control_flow = ControlFlow::WaitUntil(deadline);
        }
    });
}
