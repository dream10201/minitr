use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY, VK_CONTROL, VK_INSERT, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RWIN, VK_SHIFT,
};

use super::window::Target;
use crate::hotkey::{Key, Modifiers, Trigger};

pub(super) fn is_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(vk.0.into()) as u16 & 0x8000 != 0 }
}

/// A key event as a keyboard would produce it: input methods and apps that go by
/// the scan code do not recognise a modifier that arrives without one.
fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0.into(), MAPVK_VK_TO_VSC_EX) };
    let mut flags = if up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    // Without the extended flag Insert arrives as numpad 0.
    if vk == VK_INSERT || scan >> 8 == 0xE0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: (scan & 0xFF) as u16,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn send(inputs: &[INPUT]) -> usize {
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) as usize }
}

pub fn mask_modifier_release() {
    if !is_down(VK_CONTROL)
        && [VK_MENU, VK_LWIN, VK_RWIN].into_iter().any(is_down)
        && send(&[key(VK_CONTROL, false), key(VK_CONTROL, true)]) == 1
    {
        send(&[key(VK_CONTROL, true)]);
    }
}

pub fn trigger_held(trigger: Trigger) -> bool {
    [VK_MENU, VK_CONTROL, VK_SHIFT, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(is_down)
        || match trigger {
            Trigger::MiddleDoubleClick => is_down(VK_MBUTTON),
            Trigger::Chord(_, key) => is_down(VIRTUAL_KEY(key.vk())),
            Trigger::DoubleTap(_) => false,
        }
}

pub fn copy_with_insert(target: Target, trigger: Trigger) -> bool {
    let inputs = [
        key(VK_CONTROL, false),
        key(VK_INSERT, false),
        key(VK_INSERT, true),
        key(VK_CONTROL, true),
    ];
    if trigger_held(trigger) || is_down(VK_INSERT) || !target.is_current() {
        return false;
    }
    let sent = send(&inputs);
    if sent != inputs.len() {
        if sent == 2 {
            send(&inputs[2..]);
        } else if sent != 0 {
            send(&inputs[3..]);
        }
        log::warn!("copy shortcut incomplete ({sent}/4)");
        return false;
    }
    true
}

/// The chord being pressed, read from the UI thread's synchronized key state while
/// handling a key-down message. Independent of keyboard layout and Shift mapping.
pub fn pressed_chord() -> Option<(Modifiers, Key)> {
    let held = |vk: u16| unsafe { GetKeyState(vk.into()) as u16 & 0x8000 != 0 };
    let key = Key::all().find(|key| held(key.vk()))?;
    let modifiers = Modifiers {
        ctrl: held(VK_CONTROL.0),
        alt: held(VK_MENU.0),
        shift: held(VK_SHIFT.0),
        win: held(VK_LWIN.0) || held(VK_RWIN.0),
    };
    Some((modifiers, key))
}
