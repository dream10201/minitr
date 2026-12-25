use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RAWKEYBOARD, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, HHOOK, HWND_MESSAGE, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, RI_KEY_BREAK, RI_KEY_E0, SM_CXDOUBLECLK, SM_CYDOUBLECLK,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_APP, WM_HOTKEY, WM_INPUT,
    WM_MBUTTONDOWN, WM_QUIT,
};
use windows::core::w;

use crate::hotkey::{DoubleClick, DoubleTap, Modifiers, Trigger};

const HOTKEY_ID: i32 = 0x3572;
const MIDDLE_PRESS: u32 = WM_APP + 1;

enum Detector {
    HotKey,
    Keyboard(HWND, DoubleTap),
    Mouse(HHOOK, DoubleClick),
}

impl Detector {
    fn install(trigger: Trigger, interval_ms: u32) -> Result<Self> {
        let module = || unsafe { GetModuleHandleW(None) }.ok().map(Into::into);
        unsafe {
            Ok(match trigger {
                Trigger::Chord(modifiers, key) => {
                    RegisterHotKey(
                        None,
                        HOTKEY_ID,
                        hotkey_modifiers(modifiers) | MOD_NOREPEAT,
                        key.vk().into(),
                    )
                    .with_context(|| {
                        format!("热键 {} 注册失败，可能被其他程序占用", trigger.label())
                    })?;
                    Self::HotKey
                }
                Trigger::DoubleTap(modifier) => {
                    let hwnd = CreateWindowExW(
                        Default::default(),
                        w!("STATIC"),
                        None,
                        Default::default(),
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        None,
                        None,
                    )
                    .context("无法创建键盘消息窗口")?;
                    if let Err(error) = register_keyboard(Some(hwnd)) {
                        let _ = DestroyWindow(hwnd);
                        return Err(error)
                            .with_context(|| format!("{} 监听安装失败", trigger.label()));
                    }
                    let tap = DoubleTap::new(modifier, interval_ms, |vk| {
                        super::input::is_down(VIRTUAL_KEY(vk as u16))
                    });
                    Self::Keyboard(hwnd, tap)
                }
                Trigger::MiddleDoubleClick => {
                    let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module(), 0)
                        .context("鼠标中键双击监听安装失败")?;
                    let slop = (
                        GetSystemMetrics(SM_CXDOUBLECLK) / 2,
                        GetSystemMetrics(SM_CYDOUBLECLK) / 2,
                    );
                    Self::Mouse(hook, DoubleClick::new(interval_ms, slop))
                }
            })
        }
    }
}

impl Drop for Detector {
    fn drop(&mut self) {
        unsafe {
            let _ = match self {
                Self::HotKey => UnregisterHotKey(None, HOTKEY_ID),
                Self::Keyboard(hwnd, _) => {
                    let _ = register_keyboard(None);
                    DestroyWindow(*hwnd)
                }
                Self::Mouse(hook, _) => UnhookWindowsHookEx(*hook),
            };
        }
    }
}

pub struct Listener {
    id: u32,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok()
            && let Some(worker) = self.worker.take()
        {
            let _ = worker.join();
        }
    }
}

// Low-level hooks must pump messages even while another application stalls a clipboard read.
pub fn listen(
    trigger: Trigger,
    interval_ms: u32,
    fire: impl Fn() + Send + 'static,
) -> Result<Listener> {
    let (ready, started) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("minits-hotkey".into())
        .spawn(move || unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let mut detector = match Detector::install(trigger, interval_ms) {
                Ok(detector) => detector,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            if ready.send(Ok(GetCurrentThreadId())).is_err() {
                return;
            }
            loop {
                match GetMessageW(&mut msg, None, 0, 0).0 {
                    0 => break,
                    -1 => {
                        log::error!(
                            "hotkey listener stopped: {}",
                            windows::core::Error::from_thread()
                        );
                        break;
                    }
                    _ => {}
                }
                let detected = match (&mut detector, msg.message) {
                    (Detector::HotKey, WM_HOTKEY) => msg.wParam.0 == HOTKEY_ID as usize,
                    (Detector::Keyboard(hwnd, tap), WM_INPUT) if *hwnd == msg.hwnd => {
                        read_keyboard(msg.lParam).is_some_and(|key| raw_key(tap, key, msg.time))
                    }
                    (Detector::Mouse(_, click), MIDDLE_PRESS) => {
                        click.press(msg.time, msg.wParam.0 as i32, msg.lParam.0 as i32)
                    }
                    _ => false,
                };
                if !msg.hwnd.is_invalid() {
                    DispatchMessageW(&msg);
                }
                if detected {
                    log::info!(target: "hotkey", "detected {trigger}");
                    fire();
                }
            }
        })?;
    Ok(Listener {
        id: started.recv()??,
        worker: Some(worker),
    })
}

fn hotkey_modifiers(modifiers: Modifiers) -> HOT_KEY_MODIFIERS {
    [
        (modifiers.ctrl, MOD_CONTROL),
        (modifiers.alt, MOD_ALT),
        (modifiers.shift, MOD_SHIFT),
        (modifiers.win, MOD_WIN),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .fold(HOT_KEY_MODIFIERS(0), |acc, (_, flag)| acc | flag)
}

fn register_keyboard(window: Option<HWND>) -> windows::core::Result<()> {
    let device = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x06,
        dwFlags: if window.is_some() {
            RIDEV_INPUTSINK
        } else {
            RIDEV_REMOVE
        },
        hwndTarget: window.unwrap_or_default(),
    };
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
}

fn read_keyboard(param: LPARAM) -> Option<RAWKEYBOARD> {
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let read = unsafe {
        GetRawInputData(
            HRAWINPUT(param.0 as _),
            RID_INPUT,
            Some((&raw mut input).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX {
        log::warn!(
            "cannot read keyboard input: {}",
            windows::core::Error::from_thread()
        );
        return None;
    }
    if input.header.dwType != RIM_TYPEKEYBOARD.0
        || (read as usize) < size_of::<RAWINPUTHEADER>() + size_of::<RAWKEYBOARD>()
    {
        return None;
    }
    Some(unsafe { input.data.keyboard })
}

fn raw_key(tap: &mut DoubleTap, key: RAWKEYBOARD, time: u32) -> bool {
    if key.VKey >= 0xff || key.MakeCode == 0xff {
        return false;
    }
    let flags = u32::from(key.Flags);
    let extended = flags & RI_KEY_E0 != 0;
    let vk = match VIRTUAL_KEY(key.VKey) {
        VK_CONTROL if extended => VK_RCONTROL,
        VK_CONTROL => VK_LCONTROL,
        VK_MENU if extended => VK_RMENU,
        VK_MENU => VK_LMENU,
        VK_SHIFT if key.MakeCode == 0x36 => VK_RSHIFT,
        VK_SHIFT => VK_LSHIFT,
        vk => vk,
    };
    tap.key(u32::from(vk.0), flags & RI_KEY_BREAK == 0, time)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && wparam.0 as u32 == WM_MBUTTONDOWN {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if info.flags & LLMHF_INJECTED == 0 {
            let _ = unsafe {
                PostThreadMessageW(
                    GetCurrentThreadId(),
                    MIDDLE_PRESS,
                    WPARAM(info.pt.x as usize),
                    LPARAM(info.pt.y as isize),
                )
            };
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::Modifier;
    use windows::Win32::UI::Input::GetRegisteredRawInputDevices;

    fn ctrl(flags: u32) -> RAWKEYBOARD {
        RAWKEYBOARD {
            VKey: VK_CONTROL.0,
            MakeCode: 0x1d,
            Flags: flags as u16,
            ..Default::default()
        }
    }

    #[test]
    fn raw_ctrl_fires_on_second_release_only() {
        let mut tap = DoubleTap::new(Modifier::Ctrl, 500, |_| true);
        for flags in [0, RI_KEY_E0] {
            assert!(!raw_key(&mut tap, ctrl(flags), 10));
            assert!(!raw_key(&mut tap, ctrl(flags | RI_KEY_BREAK), 60));
            assert!(!raw_key(&mut tap, ctrl(flags), 110));
            assert!(raw_key(&mut tap, ctrl(flags | RI_KEY_BREAK), 160));
        }
    }

    #[test]
    fn raw_ctrl_rejects_overlapping_sides_and_shortcuts() {
        let mut tap = DoubleTap::new(Modifier::Ctrl, 500, |_| true);
        for other in [
            ctrl(RI_KEY_E0),
            RAWKEYBOARD {
                VKey: 0x43,
                ..Default::default()
            },
        ] {
            let mut release = other;
            release.Flags |= RI_KEY_BREAK as u16;
            let keys = [
                ctrl(0),
                ctrl(RI_KEY_BREAK),
                ctrl(0),
                other,
                release,
                ctrl(RI_KEY_BREAK),
            ];
            for (i, key) in keys.into_iter().enumerate() {
                assert!(!raw_key(&mut tap, key, i as u32 * 20));
            }
        }
    }

    #[test]
    fn keyboard_registration_is_released_and_can_be_rearmed() {
        let count = || {
            let mut count = 0;
            let result = unsafe {
                GetRegisteredRawInputDevices(None, &mut count, size_of::<RAWINPUTDEVICE>() as u32)
            };
            assert_ne!(result, u32::MAX);
            count
        };
        let before = count();
        for _ in 0..2 {
            let listener = listen(Trigger::DoubleTap(Modifier::Ctrl), 500, || {}).unwrap();
            assert_eq!(count(), before + 1);
            drop(listener);
            assert_eq!(count(), before);
        }
    }
}
