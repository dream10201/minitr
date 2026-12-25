use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::FutureExt as _;
use futures::channel::oneshot;
use gpui_kit::BackgroundExecutor;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationTextPattern, UIA_TextPatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_INSERT;

use super::{
    clipboard::{self, Snapshot},
    input,
    window::{Handle, Target},
};
use crate::{hotkey::Trigger, settings::Capture};

pub async fn capture(
    target: Target,
    owner: Option<Handle>,
    seen: &Cell<u32>,
    trigger: Trigger,
    methods: Vec<Capture>,
    executor: &BackgroundExecutor,
) -> Option<String> {
    let sleep = |ms| executor.timer(Duration::from_millis(ms));
    let snapshot = || Snapshot::take(owner?, target, seen);
    for method in methods {
        if !target.is_current() {
            return None;
        }
        let text = match method {
            Capture::Clipboard => futures::select! {
                text = clipboard::unseen_text(seen, executor).fuse() => text.unwrap_or_default(),
                _ = sleep(300).fuse() => String::new(),
            },
            Capture::Automation => futures::select! {
                text = selected_text().fuse() => text.unwrap_or_default(),
                _ = sleep(300).fuse() => String::new(),
            },
            Capture::Copy | Capture::CtrlInsert => {
                if method == Capture::CtrlInsert {
                    if trigger.is_ctrl_chord(VK_INSERT.0) {
                        continue;
                    }
                    for _ in 0..20 {
                        if !input::trigger_held(trigger) {
                            break;
                        }
                        sleep(15).await;
                    }
                    if !target.is_current() {
                        return None;
                    }
                    if input::trigger_held(trigger) {
                        continue;
                    }
                }
                let Some(mut snapshot) = snapshot() else {
                    continue;
                };
                if !snapshot.send(|target| {
                    if method == Capture::Copy {
                        target.copy_selection()
                    } else {
                        input::copy_with_insert(target, trigger)
                    }
                }) {
                    continue;
                }
                // Some controls return from WM_COPY before publishing the selection.
                let mut copied = snapshot.copied_text();
                for _ in 0..20 {
                    if copied.is_some() {
                        break;
                    }
                    sleep(15).await;
                    if !target.is_current() {
                        return None;
                    }
                    copied = snapshot.copied_text();
                }
                copied.unwrap_or_default()
            }
        };
        if !text.trim().is_empty() {
            return target.is_current().then_some(text);
        }
    }
    target.is_current().then(String::new)
}

/// Reads the focused control's selection through UI Automation, without touching the
/// clipboard. The target app can stall the call for seconds, so it runs on its own
/// thread and the caller decides how long to wait.
fn selected_text() -> oneshot::Receiver<String> {
    let (sender, receiver) = oneshot::channel();
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::Acquire) {
        return receiver;
    }
    let worker = std::thread::Builder::new()
        .name("minits-selection".into())
        .spawn(move || {
            let text = unsafe {
                let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                let text = read().unwrap_or_default();
                if initialized {
                    CoUninitialize();
                }
                text
            };
            BUSY.store(false, Ordering::Release);
            let _ = sender.send(text);
        });
    if let Err(error) = worker {
        BUSY.store(false, Ordering::Release);
        log::warn!("selection unavailable: {error}");
    }
    receiver
}

unsafe fn read() -> windows::core::Result<String> {
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let pattern: IUIAutomationTextPattern = automation
            .GetFocusedElement()?
            .GetCurrentPatternAs(UIA_TextPatternId)?;
        let ranges = pattern.GetSelection()?;
        let mut text = String::new();
        for index in 0..ranges.Length()? {
            text.push_str(&ranges.GetElement(index)?.GetText(-1)?.to_string());
        }
        Ok(text)
    }
}
