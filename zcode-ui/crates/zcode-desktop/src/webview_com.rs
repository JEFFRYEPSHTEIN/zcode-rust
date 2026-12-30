use crate::sync_bridge::{CookieInput, DesktopEvent, GlassFrameCache};
use std::sync::{Arc, Mutex};
use tao::event_loop::EventLoopProxy;
use wry::WebView;

fn fnv1a_sample(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (bytes.len() as u64);
    let step = (bytes.len() / 256).max(1);
    let mut i = 0usize;
    while i < bytes.len() {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
        i += step;
    }
    h
}

#[allow(unsafe_code)]
pub(crate) fn notify_parent_position_changed(webview: &WebView) {
    use wry::WebViewExtWindows;
    let controller = webview.controller();
    let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
}

#[allow(unsafe_code)]
pub(crate) fn get_parent_window(webview: &WebView) -> Option<windows::Win32::Foundation::HWND> {
    use wry::WebViewExtWindows;
    let controller = webview.controller();
    let mut hwnd = windows::Win32::Foundation::HWND::default();
    unsafe { controller.ParentWindow(&mut hwnd) }.ok()?;
    if hwnd.0.is_null() { None } else { Some(hwnd) }
}

/// Reparents the `ICoreWebView2Controller` to `target_hwnd` via `SetParentWindow`
/// (required by WebView2/DirectComposition when moving across top-level HWNDs),
/// returning `true` if the parent actually changed.
#[allow(unsafe_code)]
pub(crate) fn set_parent_window(
    webview: &WebView,
    target_hwnd: windows::Win32::Foundation::HWND,
) -> Result<bool, String> {
    use wry::WebViewExtWindows;
    let controller = webview.controller();
    let mut current = windows::Win32::Foundation::HWND::default();
    if unsafe { controller.ParentWindow(&mut current) }.is_ok() && current.0 == target_hwnd.0 {
        return Ok(false);
    }
    let _ = unsafe { controller.SetIsVisible(false) };
    unsafe { controller.SetParentWindow(target_hwnd) }
        .map_err(|e| format!("SetParentWindow: {e}"))?;
    let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
    Ok(true)
}

#[allow(unsafe_code)]
pub(crate) fn set_controller_bounds_and_visible(
    webview: &WebView,
    width: i32,
    height: i32,
    visible: bool,
) {
    use windows::Win32::Foundation::RECT;
    use wry::WebViewExtWindows;
    let controller = webview.controller();
    let rect = RECT {
        left: 0,
        top: 0,
        right: width.max(1),
        bottom: height.max(1),
    };
    let _ = unsafe { controller.SetBounds(rect) };
    let _ = unsafe { controller.SetIsVisible(visible) };
    if visible {
        let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
    }
}

#[allow(unsafe_code)]
pub(crate) fn set_tab_muted(webview: &WebView, muted: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    if let Ok(core) = unsafe { controller.CoreWebView2() }
        && let Ok(core8) = core.cast::<ICoreWebView2_8>()
    {
        let _ = unsafe { core8.SetIsMuted(muted) };
    }
}

#[allow(unsafe_code)]
pub(crate) fn configure_child_audio(
    webview: &WebView,
    proxy: EventLoopProxy<DesktopEvent>,
    tab_id: String,
    initial_muted: bool,
) {
    use webview2_com::{
        IsDocumentPlayingAudioChangedEventHandler, IsMutedChangedEventHandler,
        Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY,
            COREWEBVIEW2_PERMISSION_STATE_ALLOW, ICoreWebView2_8,
        },
        PermissionRequestedEventHandler,
    };
    use windows_core::{BOOL, Interface};
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    if let Ok(core) = unsafe { controller.CoreWebView2() } {
        if let Ok(core8) = core.cast::<ICoreWebView2_8>() {
            let _ = unsafe { core8.SetIsMuted(initial_muted) };

            let playing_proxy = proxy.clone();
            let playing_tid = tab_id.clone();
            let mut playing_token = 0i64;
            let playing_handler =
                IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(sender) = sender
                        && let Ok(c8) = sender.cast::<ICoreWebView2_8>()
                    {
                        let mut playing = BOOL(0);
                        let mut muted = BOOL(0);
                        let _ = unsafe { c8.IsDocumentPlayingAudio(&mut playing) };
                        let _ = unsafe { c8.IsMuted(&mut muted) };
                        let _ = playing_proxy.send_event(DesktopEvent::ChildAudio {
                            tab_id: playing_tid.clone(),
                            playing_audio: playing.as_bool(),
                            muted: muted.as_bool(),
                        });
                    }
                    Ok(())
                }));
            let _ = unsafe {
                core8.add_IsDocumentPlayingAudioChanged(&playing_handler, &mut playing_token)
            };

            let mute_proxy = proxy;
            let mute_tid = tab_id;
            let mut mute_token = 0i64;
            let mute_handler = IsMutedChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(sender) = sender
                    && let Ok(c8) = sender.cast::<ICoreWebView2_8>()
                {
                    let mut playing = BOOL(0);
                    let mut muted = BOOL(0);
                    let _ = unsafe { c8.IsDocumentPlayingAudio(&mut playing) };
                    let _ = unsafe { c8.IsMuted(&mut muted) };
                    let _ = mute_proxy.send_event(DesktopEvent::ChildAudio {
                        tab_id: mute_tid.clone(),
                        playing_audio: playing.as_bool(),
                        muted: muted.as_bool(),
                    });
                }
                Ok(())
            }));
            let _ = unsafe { core8.add_IsMutedChanged(&mute_handler, &mut mute_token) };
        }
        let mut token = 0i64;
        let handler = PermissionRequestedEventHandler::create(Box::new(|_, args| {
            if let Some(args) = args {
                let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                if unsafe { args.PermissionKind(&mut kind) }.is_ok()
                    && kind == COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY
                {
                    let _ = unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW) };
                }
            }
            Ok(())
        }));
        let _ = unsafe { core.add_PermissionRequested(&handler, &mut token) };
    }
}

#[allow(unsafe_code)]
pub(crate) fn set_tab_memory_level(webview: &WebView, low: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        ICoreWebView2_8, ICoreWebView2_19,
    };
    use windows_core::{BOOL, Interface};
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    if let Ok(core) = unsafe { controller.CoreWebView2() } {
        let mut active_audible = false;
        if let Ok(core8) = core.cast::<ICoreWebView2_8>() {
            let mut playing = BOOL(0);
            let mut muted = BOOL(0);
            let _ = unsafe { core8.IsDocumentPlayingAudio(&mut playing) };
            let _ = unsafe { core8.IsMuted(&mut muted) };
            active_audible = playing.as_bool() && !muted.as_bool();
        }
        if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
            // Never throttle a tab that is actively playing unmuted audio (e.g. Spotify/YouTube).
            let level = if low && !active_audible {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
            } else {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
            };
            let _ = unsafe { core19.SetMemoryUsageTargetLevel(level) };
        }
    }
}

#[allow(unsafe_code)]
pub(crate) fn capture_glass_preview(
    webview: &WebView,
    glass_cache: Arc<Mutex<GlassFrameCache>>,
    proxy: EventLoopProxy<DesktopEvent>,
) {
    use webview2_com::{
        CapturePreviewCompletedHandler,
        Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG,
    };
    use windows::Win32::{
        Foundation::HGLOBAL,
        System::{
            Com::{
                STATFLAG_NONAME, STATSTG,
                StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream},
            },
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        },
    };
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    let Ok(core) = (unsafe { controller.CoreWebView2() }) else {
        return;
    };
    let Ok(stream) = (unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }) else {
        return;
    };
    let stream_for_cb = stream.clone();
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
        if hr.is_ok() {
            let mut stat = STATSTG::default();
            let stream_len = unsafe {
                if stream_for_cb.Stat(&mut stat, STATFLAG_NONAME).is_ok() {
                    stat.cbSize as usize
                } else {
                    0
                }
            };
            if let Ok(hmem) = unsafe { GetHGlobalFromStream(&stream_for_cb) } {
                let alloc_len = unsafe { GlobalSize(hmem) };
                let len = if stream_len > 0 && stream_len <= alloc_len {
                    stream_len
                } else {
                    alloc_len
                };
                if len > 0 {
                    let ptr = unsafe { GlobalLock(hmem) };
                    if !ptr.is_null() {
                        let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
                        let hash = fnv1a_sample(slice);
                        let mut changed = true;
                        let mut seq = 0u64;
                        if let Ok(mut guard) = glass_cache.lock() {
                            if guard.hash == hash && guard.bytes.len() == len {
                                changed = false;
                                seq = guard.seq;
                            } else {
                                guard.bytes = axum::body::Bytes::copy_from_slice(slice);
                                guard.hash = hash;
                                guard.seq = guard.seq.wrapping_add(1).max(1);
                                seq = guard.seq;
                            }
                        }
                        let _ = unsafe { GlobalUnlock(hmem) };
                        let _ = proxy.send_event(DesktopEvent::GlassFrameReady { changed, seq });
                    }
                }
            }
        }
        Ok(())
    }));
    let _ = unsafe {
        core.CapturePreview(
            COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG,
            &stream,
            &handler,
        )
    };
}

#[allow(unsafe_code)]
pub(crate) fn apply_cookies_to_webview(
    webview: &WebView,
    cookies: &[CookieInput],
) -> Result<usize, String> {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
    use windows_core::{HSTRING, Interface};
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    let core = unsafe { controller.CoreWebView2() }.map_err(|e| format!("CoreWebView2: {e}"))?;
    let core2: ICoreWebView2_2 = core.cast().map_err(|e| format!("ICoreWebView2_2: {e}"))?;
    let manager = unsafe { core2.CookieManager() }.map_err(|e| format!("CookieManager: {e}"))?;

    let mut added = 0usize;
    for c in cookies {
        if c.name.trim().is_empty() || c.domain.trim().is_empty() {
            continue;
        }
        let path = c.path.as_deref().filter(|s| !s.is_empty()).unwrap_or("/");
        let name_h = HSTRING::from(c.name.as_str());
        let val_h = HSTRING::from(c.value.as_str());
        let dom_h = HSTRING::from(c.domain.as_str());
        let path_h = HSTRING::from(path);
        let Ok(cookie) = (unsafe { manager.CreateCookie(&name_h, &val_h, &dom_h, &path_h) }) else {
            continue;
        };
        let _ = unsafe { cookie.SetIsSecure(c.secure) };
        let _ = unsafe { cookie.SetIsHttpOnly(c.http_only) };
        if let Some(exp) = c.expires
            && exp.is_finite()
            && exp > 0.0
        {
            let _ = unsafe { cookie.SetExpires(exp) };
        }
        if unsafe { manager.AddOrUpdateCookie(&cookie) }.is_ok() {
            added += 1;
        }
    }
    Ok(added)
}

/// A hidden controller is mandatory for TrySuspend. Treat unsupported or failed
/// audio queries as potentially audible, even for a muted tab.
pub(crate) fn tab_can_suspend(webview: &WebView) -> bool {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
    use windows_core::{BOOL, Interface};
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    let mut visible = BOOL(1);
    let mut playing = BOOL(1);
    unsafe {
        controller.IsVisible(&mut visible).is_ok()
            && !visible.as_bool()
            && controller
                .CoreWebView2()
                .and_then(|core| core.cast::<ICoreWebView2_8>())
                .and_then(|audio| audio.IsDocumentPlayingAudio(&mut playing))
                .is_ok()
            && !playing.as_bool()
    }
}

pub(crate) fn try_suspend_tab(
    webview: &WebView,
    proxy: EventLoopProxy<DesktopEvent>,
    tab_id: String,
    ticket: u64,
) -> windows_core::Result<()> {
    use webview2_com::{
        Microsoft::Web::WebView2::Win32::ICoreWebView2_3, TrySuspendCompletedHandler,
    };
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let core = unsafe { webview.controller().CoreWebView2()? }.cast::<ICoreWebView2_3>()?;
    let handler = TrySuspendCompletedHandler::create(Box::new(move |result, suspended| {
        let _ = proxy.send_event(DesktopEvent::SuspendResult {
            tab_id,
            ticket,
            success: result.is_ok() && suspended,
        });
        Ok(())
    }));
    unsafe { core.TrySuspend(&handler) }
}

pub(crate) fn resume_tab(webview: &WebView) -> windows_core::Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let core = unsafe { webview.controller().CoreWebView2()? }.cast::<ICoreWebView2_3>()?;
    unsafe { core.Resume() }
}
