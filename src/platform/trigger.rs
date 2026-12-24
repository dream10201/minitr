use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, GetSystemMetrics, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
    LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SM_CXDOUBLECLK, SM_CYDOUBLECLK, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_MBUTTONDOWN, WM_QUIT, WM_SYSKEYDOWN,
    WM_SYSKEYUP,
};

use crate::hotkey::{DoubleClick, DoubleTap, Modifiers, Trigger};

const HOTKEY_ID: i32 = 0x3572;

enum Detector {
    HotKey,
    Keyboard(HHOOK, DoubleTap),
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
                    let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module(), 0)
                        .with_context(|| format!("{} 监听安装失败", trigger.label()))?;
                    let tap = DoubleTap::new(modifier, interval_ms, |vk| {
                        super::input::is_down(VIRTUAL_KEY(vk as u16))
                    });
                    Self::Keyboard(hook, tap)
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
                Self::Keyboard(hook, _) | Self::Mouse(hook, _) => UnhookWindowsHookEx(*hook),
            };
        }
    }
}

struct Active {
    detector: Detector,
    fire: Rc<dyn Fn()>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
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
            let detector = match Detector::install(trigger, interval_ms) {
                Ok(detector) => detector,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            ACTIVE.set(Some(Active {
                detector,
                fire: Rc::new(fire),
            }));
            if ready.send(Ok(GetCurrentThreadId())).is_ok() {
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    if msg.message == WM_HOTKEY && msg.wParam.0 == HOTKEY_ID as usize {
                        feed(|detector| matches!(detector, Detector::HotKey));
                    }
                }
            }
            drop(ACTIVE.take());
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

fn feed(detect: impl FnOnce(&mut Detector) -> bool) {
    let fire = ACTIVE.with_borrow_mut(|active| {
        let active = active.as_mut()?;
        detect(&mut active.detector).then(|| active.fire.clone())
    });
    if let Some(fire) = fire {
        fire();
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let message = wparam.0 as u32;
        let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
        let up = matches!(message, WM_KEYUP | WM_SYSKEYUP);
        if (down || up) && !info.flags.contains(LLKHF_INJECTED) {
            feed(|detector| match detector {
                Detector::Keyboard(_, tap) => tap.key(info.vkCode, down, info.time),
                _ => false,
            });
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && wparam.0 as u32 == WM_MBUTTONDOWN {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if info.flags & LLMHF_INJECTED == 0 {
            feed(|detector| match detector {
                Detector::Mouse(_, click) => click.press(info.time, info.pt.x, info.pt.y),
                _ => false,
            });
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
