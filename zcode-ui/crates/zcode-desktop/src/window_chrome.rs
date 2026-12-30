use std::io;
use tao::window::Window;
use wry::{Rect, dpi};

pub(crate) fn make_z_icon() -> Option<tao::window::Icon> {
    const ICON_SIZE: u32 = 64;
    const ICON_RGBA: &[u8] = include_bytes!("../assets/app_icon_64x64.rgba");
    tao::window::Icon::from_rgba(ICON_RGBA.to_vec(), ICON_SIZE, ICON_SIZE).ok()
}

#[allow(unsafe_code)]
pub(crate) fn apply_dark_titlebar(window: &Window) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
    let dark_mode: i32 = 1;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&raw const dark_mode).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }
    sync_window_corners(window);
}

/// Keeps window corners flush and crisp:
/// - Maximized: `DWMWCP_DONOTROUND` (1) + `DWMWA_COLOR_NONE` so the original ZCode
///   surface fills all 4 screen corners edge-to-edge with zero desktop bleed.
/// - Restored: `DWMWCP_ROUNDSMALL` (3) with a matching `#161616` border.
#[allow(unsafe_code)]
pub(crate) fn sync_window_corners(window: &Window) {
    use std::sync::atomic::{AtomicI8, Ordering};
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    static LAST_MAXIMIZED: AtomicI8 = AtomicI8::new(-1);

    let maximized = window.is_maximized();
    let next_state = i8::from(maximized);
    if LAST_MAXIMIZED.swap(next_state, Ordering::Relaxed) == next_state {
        return;
    }

    let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
    // 1 = DWMWCP_DONOTROUND (flush 90° corners when maximized),
    // 3 = DWMWCP_ROUNDSMALL (crisp even small corners when windowed).
    let corner_pref: u32 = if maximized { 1 } else { 3 };
    // 0xFFFFFFFE = DWMWA_COLOR_NONE: suppress DWM 1px outer ring in both dark & light themes.
    let border_color: u32 = 0xFFFF_FFFE;
    unsafe {
        // DWMWA_WINDOW_CORNER_PREFERENCE = 33
        let _ = DwmSetWindowAttribute(
            hwnd,
            33,
            (&raw const corner_pref).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        // DWMWA_BORDER_COLOR = 34
        let _ = DwmSetWindowAttribute(
            hwnd,
            34,
            (&raw const border_color).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

pub(crate) struct BackdropHost {
    hwnd: windows::Win32::Foundation::HWND,
    visible: std::cell::Cell<bool>,
}

#[allow(unsafe_code)]
impl BackdropHost {
    /// Borderless non-activating tool window positioned strictly behind the main ZCode window
    /// in Glass Mode so Windows DWM composites the live 60/120/144 FPS WebView2 directly behind
    /// the translucent ZCode UI with 0% CPU and zero JPEG capture.
    pub(crate) fn new() -> io::Result<Self> {
        use windows::{
            Win32::{
                System::LibraryLoader::GetModuleHandleW,
                UI::WindowsAndMessaging::{
                    CreateWindowExW, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE,
                    WS_EX_TOOLWINDOW, WS_POPUP,
                },
            },
            core::{PCWSTR, w},
        };

        let hinst = unsafe { GetModuleHandleW(PCWSTR::null()) }.unwrap_or_default();
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinst.into()),
                None,
            )
        }
        .map_err(|e| io::Error::other(format!("Failed to create BackdropHost HWND: {e}")))?;

        Ok(Self {
            hwnd,
            visible: std::cell::Cell::new(false),
        })
    }

    pub(crate) fn hwnd(&self) -> windows::Win32::Foundation::HWND {
        self.hwnd
    }

    pub(crate) fn show_behind(
        &self,
        main_window: &Window,
        client_x: i32,
        client_y: i32,
        w: i32,
        h: i32,
    ) -> (i32, i32, i32, i32) {
        use tao::platform::windows::WindowExtWindows;
        use windows::Win32::{
            Foundation::{HWND, POINT},
            Graphics::Gdi::ClientToScreen,
            UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos},
        };

        let main_hwnd = HWND(main_window.hwnd() as *mut core::ffi::c_void);
        let mut pt = POINT {
            x: client_x,
            y: client_y,
        };
        let sw = w.max(1);
        let sh = h.max(1);
        unsafe {
            let _ = ClientToScreen(main_hwnd, &mut pt);
            let _ = SetWindowPos(
                self.hwnd,
                Some(main_hwnd),
                pt.x,
                pt.y,
                sw,
                sh,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        self.visible.set(true);
        (pt.x, pt.y, sw, sh)
    }

    pub(crate) fn hide(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
        if !self.visible.replace(false) {
            return;
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

#[allow(unsafe_code)]
impl Drop for BackdropHost {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

pub(crate) struct ClipHost {
    hwnd: windows::Win32::Foundation::HWND,
    last_rgn_key: std::cell::RefCell<Option<(i32, i32, Vec<(i32, i32, i32, i32, i32)>)>>,
}

#[allow(unsafe_code)]
impl ClipHost {
    pub(crate) fn new(parent: &Window) -> io::Result<Self> {
        use tao::platform::windows::WindowExtWindows;
        use windows::{
            Win32::{
                Foundation::HWND,
                System::LibraryLoader::GetModuleHandleW,
                UI::WindowsAndMessaging::{
                    CreateWindowExW, WINDOW_EX_STYLE, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
                },
            },
            core::{PCWSTR, w},
        };

        let parent_hwnd = HWND(parent.hwnd() as *mut core::ffi::c_void);
        let hinst = unsafe { GetModuleHandleW(PCWSTR::null()) }.unwrap_or_default();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                Some(parent_hwnd),
                None,
                Some(hinst.into()),
                None,
            )
        }
        .map_err(|e| io::Error::other(format!("Failed to create ClipHost HWND: {e}")))?;

        Ok(Self {
            hwnd,
            last_rgn_key: std::cell::RefCell::new(None),
        })
    }

    /// Punch exact rounded-rect holes out of `ClipHost` for floating React tooltips/popovers
    /// so they render cleanly above WebView2 with zero horizontal strip clipped off the video.
    pub(crate) fn set_cutouts(&self, phys_w: i32, phys_h: i32, cutouts: &[(i32, i32, i32, i32, i32)]) {
        use windows::Win32::Graphics::Gdi::{
            CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, RGN_DIFF, SetWindowRgn,
        };

        let next_key = if cutouts.is_empty() {
            None
        } else {
            Some((phys_w, phys_h, cutouts.to_vec()))
        };
        {
            let mut prev = self.last_rgn_key.borrow_mut();
            if *prev == next_key {
                return;
            }
            *prev = next_key;
        }

        unsafe {
            if cutouts.is_empty() {
                let _ = SetWindowRgn(self.hwnd, None, true);
                return;
            }
            let base = CreateRectRgn(0, 0, phys_w.max(1), phys_h.max(1));
            if base.is_invalid() {
                return;
            }
            for &(x1, y1, x2, y2, dia) in cutouts {
                if x2 <= x1 || y2 <= y1 {
                    continue;
                }
                let hole = if dia > 1 {
                    CreateRoundRectRgn(x1, y1, x2 + 1, y2 + 1, dia, dia)
                } else {
                    CreateRectRgn(x1, y1, x2, y2)
                };
                if !hole.is_invalid() {
                    let _ = CombineRgn(Some(base), Some(base), Some(hole), RGN_DIFF);
                    let _ = DeleteObject(hole.into());
                }
            }
            // SetWindowRgn takes ownership of `base` on success (non-zero return).
            if SetWindowRgn(self.hwnd, Some(base), true) == 0 {
                let _ = DeleteObject(base.into());
            }
        }
    }

    pub(crate) fn set_rect_and_visible(&self, x: i32, y: i32, w: i32, h: i32, visible: bool) {
        use windows::Win32::UI::WindowsAndMessaging::{
            HWND_TOP, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SetWindowPos, ShowWindow,
        };
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOP),
                x,
                y,
                w.max(1),
                h.max(1),
                SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNA, ShowWindow};
        unsafe {
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

#[allow(unsafe_code)]
impl Drop for ClipHost {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[allow(unsafe_code)]
impl raw_window_handle::HasWindowHandle for ClipHost {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        let nz = std::num::NonZeroIsize::new(self.hwnd.0 as isize)
            .ok_or(raw_window_handle::HandleError::Unavailable)?;
        let handle = raw_window_handle::Win32WindowHandle::new(nz);
        Ok(unsafe {
            raw_window_handle::WindowHandle::borrow_raw(raw_window_handle::RawWindowHandle::Win32(
                handle,
            ))
        })
    }
}

pub(crate) fn make_physical_rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        position: dpi::PhysicalPosition::new(x, y).into(),
        size: dpi::PhysicalSize::new(width.max(1) as u32, height.max(1) as u32).into(),
    }
}
