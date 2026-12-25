use std::cell::Cell;

use gpui_kit::BackgroundExecutor;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;

use super::window::{Handle, Target, process_id};

const MAX_BYTES: usize = 16 * 1024 * 1024;

struct Session;

impl Session {
    fn open(owner: Option<Handle>) -> Option<Self> {
        unsafe { OpenClipboard(owner.map(Handle::hwnd)) }.ok()?;
        Some(Self)
    }

    fn finish_write(self, owner: Handle, seen: &Cell<u32>) {
        // Closing the clipboard can publish additional formats and advance its sequence.
        drop(self);
        let sequence = sequence_number();
        if unsafe { GetClipboardOwner() }.ok() == Some(owner.hwnd()) {
            seen.set(sequence);
        }
    }

    fn read(&self, format: u32, limit: usize) -> Option<Vec<u8>> {
        let memory = HGLOBAL(unsafe { GetClipboardData(format) }.ok()?.0);
        unsafe {
            let size = GlobalSize(memory);
            if size == 0 || size > limit {
                return None;
            }
            let data = GlobalLock(memory) as *const u8;
            if data.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(data, size).to_vec();
            let _ = GlobalUnlock(memory);
            Some(bytes)
        }
    }

    fn text(&self) -> Option<String> {
        let bytes = self.read(CF_UNICODETEXT.0.into(), MAX_BYTES)?;
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .take_while(|&unit| unit != 0);
        Some(
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect(),
        )
    }

    fn write(&self, format: u32, bytes: &[u8]) -> bool {
        unsafe {
            let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
                return false;
            };
            let data = GlobalLock(memory) as *mut u8;
            if data.is_null() {
                let _ = GlobalFree(Some(memory));
                return false;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            let _ = GlobalUnlock(memory);
            if SetClipboardData(format, Some(HANDLE(memory.0))).is_err() {
                let _ = GlobalFree(Some(memory));
                return false;
            }
            true
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub async fn unseen_text(seen: &Cell<u32>, executor: &BackgroundExecutor) -> Option<String> {
    let sequence = sequence_number();
    if seen.get() == sequence {
        return None;
    }
    let (text, sequence) = executor
        .spawn(async move {
            let session = Session::open(None)?;
            if sequence_number() != sequence {
                return None;
            }
            Some((session.text()?, sequence_number()))
        })
        .await?;
    if sequence_number() != sequence || seen.get() == sequence {
        return None;
    }
    seen.set(sequence);
    Some(text)
}

pub fn set_text(owner: Handle, text: &str, seen: &Cell<u32>) -> bool {
    let bytes: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let Some(session) = Session::open(Some(owner)) else {
        return false;
    };
    if unsafe { EmptyClipboard() }.is_err() || !session.write(CF_UNICODETEXT.0.into(), &bytes) {
        return false;
    }
    session.finish_write(owner, seen);
    true
}

pub struct Snapshot<'a> {
    owner: Handle,
    target: Target,
    formats: Vec<(u32, Vec<u8>)>,
    sequence: u32,
    seen: &'a Cell<u32>,
    pending: bool,
}

impl<'a> Snapshot<'a> {
    pub fn take(owner: Handle, target: Target, seen: &'a Cell<u32>) -> Option<Self> {
        let session = Session::open(None)?;
        let mut formats = Vec::new();
        let mut remaining = MAX_BYTES;
        let mut format = 0;
        let mut bitmap = false;
        loop {
            format = unsafe { EnumClipboardFormats(format) };
            match format {
                0 => break,
                // Windows synthesizes CF_BITMAP from a DIB.
                2 => {
                    bitmap = true;
                    continue;
                }
                3 | 9 | 14 | 0x80 | 0x82 | 0x83 | 0x8E | 0x200..=0x3FF => return None,
                _ => {}
            }
            let bytes = session.read(format, remaining)?;
            remaining -= bytes.len();
            formats.push((format, bytes));
        }
        if (bitmap && !formats.iter().any(|(format, _)| matches!(format, 8 | 17)))
            || (formats.is_empty() && unsafe { CountClipboardFormats() } != 0)
        {
            return None;
        }
        Some(Self {
            owner,
            target,
            formats,
            sequence: sequence_number(),
            seen,
            pending: false,
        })
    }

    pub fn send(&mut self, request: impl FnOnce(Target) -> bool) -> bool {
        self.pending = self.sequence == sequence_number() && request(self.target);
        self.pending
    }

    pub fn copied_text(&mut self) -> Option<String> {
        if !self.pending || self.sequence == sequence_number() {
            return None;
        }
        let session = Session::open(Some(self.owner))?;
        self.pending = false;
        if unsafe { GetClipboardOwner() }.ok().and_then(process_id) != Some(self.target.pid) {
            return None;
        }
        let text = session.text().unwrap_or_default();
        if unsafe { EmptyClipboard() }.is_err() {
            log::warn!("could not restore clipboard");
            return Some(text);
        }
        for (format, bytes) in &self.formats {
            if !session.write(*format, bytes) {
                log::warn!("could not restore clipboard format {format}");
            }
        }
        session.finish_write(self.owner, self.seen);
        Some(text)
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        let _ = self.copied_text();
    }
}
