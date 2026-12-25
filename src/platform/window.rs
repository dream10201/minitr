//! Direct control over native windows where the framework has no hide/show or
//! placement API.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAK, DWMWA_CLOAKED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetClassNameW, GetClientRect, GetCursorPos, GetForegroundWindow,
    GetGUIThreadInfo, GetShellWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT, SW_HIDE, SW_RESTORE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SendMessageTimeoutW, SetWindowPos, ShowWindow, WM_COPY,
};
use windows::core::BOOL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    window: isize,
    focus: isize,
    pub pid: u32,
}

impl Target {
    pub fn foreground() -> Option<Self> {
        let window = unsafe { GetForegroundWindow() };
        let pid = process_id(window)?;
        if pid == std::process::id() {
            return None;
        }
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetGUIThreadInfo(0, &mut info) }.ok()?;
        (info.hwndActive == window).then_some(Self {
            window: window.0 as isize,
            focus: info.hwndFocus.0 as isize,
            pid,
        })
    }

    pub fn is_current(self) -> bool {
        Self::foreground() == Some(self)
    }

    pub fn is_desktop(self) -> bool {
        let hwnd = HWND(self.window as _);
        let mut class = [0u16; 16];
        let len = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
        hwnd == unsafe { GetShellWindow() }
            || class[..len].iter().copied().eq("WorkerW".encode_utf16())
    }

    pub(super) fn copy_selection(self) -> bool {
        let focus = HWND(self.focus as _);
        if focus.is_invalid() || process_id(focus) != Some(self.pid) || !self.is_current() {
            return false;
        }
        unsafe {
            SendMessageTimeoutW(
                focus,
                WM_COPY,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                100,
                None,
            )
            .0 != 0
        }
    }
}

pub(super) fn process_id(hwnd: HWND) -> Option<u32> {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid != 0).then_some(pid)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Handle(isize);

impl Handle {
    pub fn of(window: &gpui_kit::Window) -> Option<Self> {
        match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(Self(handle.hwnd.get())),
            _ => None,
        }
    }

    pub(super) fn hwnd(self) -> HWND {
        HWND(self.0 as _)
    }

    pub fn is_valid(self) -> bool {
        process_id(self.hwnd()) == Some(std::process::id())
    }

    pub fn show(self) {
        let hwnd = self.hwnd();
        let mode = if unsafe { IsIconic(hwnd) }.as_bool() {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        let _ = unsafe { ShowWindow(hwnd, mode) };
    }

    pub fn is_shown(self) -> bool {
        let hwnd = self.hwnd();
        let mut cloaked = 0u32;
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return false;
            }
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of_val(&cloaked) as u32,
            );
        }
        cloaked == 0
    }

    pub fn hide(self) {
        let _ = unsafe { ShowWindow(self.hwnd(), SW_HIDE) };
    }

    /// A cloaked window is shown and active but not drawn on screen.
    pub fn cloak(self, cloaked: bool) {
        let value = BOOL::from(cloaked);
        let _ = unsafe {
            DwmSetWindowAttribute(
                self.hwnd(),
                DWMWA_CLOAK,
                (&raw const value).cast(),
                size_of_val(&value) as u32,
            )
        };
    }

    pub fn is_foreground(self) -> bool {
        unsafe { GetForegroundWindow() == self.hwnd() }
    }

    /// Client area in physical pixels.
    pub fn client_size(self) -> Option<(i32, i32)> {
        let mut client = RECT::default();
        unsafe { GetClientRect(self.hwnd(), &mut client) }.ok()?;
        Some((client.right, client.bottom))
    }

    /// Windows 11 rounded corners; older systems ignore the request.
    pub fn round_corners(self) {
        let preference = DWMWCP_ROUND;
        let _ = unsafe {
            DwmSetWindowAttribute(
                self.hwnd(),
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const preference).cast(),
                size_of_val(&preference) as u32,
            )
        };
    }

    /// Resizes the client area (physical pixels) and keeps the whole window inside
    /// the work area. With `near_cursor`, also moves it just below the mouse
    /// pointer, or above it when there is no room below.
    pub fn fit(self, width: i32, height: i32, near_cursor: bool) {
        const GAP: i32 = 16;
        let hwnd = self.hwnd();
        let (mut outer, mut client) = (RECT::default(), RECT::default());
        unsafe {
            if GetWindowRect(hwnd, &mut outer).is_err() || GetClientRect(hwnd, &mut client).is_err()
            {
                return;
            }
        }
        let width = width + (outer.right - outer.left) - (client.right - client.left);
        let height = height + (outer.bottom - outer.top) - (client.bottom - client.top);

        let mut cursor = POINT::default();
        let at_cursor = near_cursor && unsafe { GetCursorPos(&mut cursor) }.is_ok();
        let monitor = if at_cursor {
            unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) }
        } else {
            unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
        };
        let Some(work) = work_area(monitor) else {
            return;
        };
        let (x, y) = if at_cursor {
            let below = cursor.y + GAP;
            let y = if below + height <= work.bottom {
                below
            } else {
                cursor.y - GAP - height
            };
            (cursor.x - width / 2, y)
        } else if near_cursor {
            (
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 2,
            )
        } else {
            (outer.left, outer.top)
        };
        let x = x.min(work.right - width).max(work.left);
        let y = y.min(work.bottom - height).max(work.top);
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }
}

fn work_area(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}
