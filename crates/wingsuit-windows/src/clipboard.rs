//! Pasting multi-line text: put it on the clipboard, Ctrl+V, then put back
//! what was there.
//!
//! Typing line breaks as Enter keys loses characters in some editors
//! (Windows 11 Notepad dropped the last letter before Enter on ~1 line in 8,
//! whatever the pause), and line breaks sent as unicode packets are ignored.
//! A paste lands exactly, at once.
//!
//! The user's clipboard is saved first, every format kept in memory (text,
//! HTML, files, images as DIB), and restored after the paste. If it holds
//! something that can't be copied back (a bitmap without a DIB, a metafile
//! alone), nothing is touched and the caller types instead. The pasted text
//! is marked so clipboard history and cloud clipboard skip it.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::core::w;

const CF_BITMAP: u32 = 2;
const CF_METAFILEPICT: u32 = 3;
const CF_PALETTE: u32 = 9;
const CF_UNICODETEXT: u32 = 13;
const CF_ENHMETAFILE: u32 = 14;
const CF_DIB: u32 = 8;
const CF_DIBV5: u32 = 17;
/// Formats that are GDI handles, not memory. CF_BITMAP and CF_PALETTE are
/// rebuilt by Windows from a DIB; the metafiles can't be copied back.
const GDI_FORMATS: &[u32] = &[CF_BITMAP, CF_METAFILEPICT, CF_PALETTE, CF_ENHMETAFILE];

struct Clipboard;

impl Clipboard {
    fn open() -> Result<Self> {
        // Another app may hold it for a moment.
        for _ in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Clipboard);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("the clipboard is busy")
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// The clipboard's contents, as (format, bytes). `None`: it holds something
/// that couldn't be put back.
/// (format, bytes) pairs.
type Contents = Vec<(u32, Vec<u8>)>;

fn save() -> Result<Option<Contents>> {
    let _c = Clipboard::open()?;
    let mut formats = Vec::new();
    let mut f = 0u32;
    loop {
        f = unsafe { EnumClipboardFormats(f) };
        if f == 0 {
            break;
        }
        formats.push(f);
    }
    let has_dib = formats.iter().any(|f| *f == CF_DIB || *f == CF_DIBV5);
    let mut saved = Vec::new();
    for f in formats {
        if GDI_FORMATS.contains(&f) {
            if f == CF_PALETTE || (f == CF_BITMAP && has_dib) {
                continue;
            }
            return Ok(None);
        }
        let Ok(h) = (unsafe { GetClipboardData(f) }) else { continue };
        let g = HGLOBAL(h.0);
        let size = unsafe { GlobalSize(g) };
        let p = unsafe { GlobalLock(g) };
        if p.is_null() || size == 0 {
            // Private (0x200-0x2FF) and other handle formats: skip them.
            continue;
        }
        let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, size) }.to_vec();
        unsafe {
            let _ = GlobalUnlock(g);
        }
        saved.push((f, bytes));
    }
    Ok(Some(saved))
}

fn put(format: u32, bytes: &[u8]) -> Result<()> {
    unsafe {
        let g = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let p = GlobalLock(g);
        if p.is_null() {
            bail!("GlobalLock failed");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        let _ = GlobalUnlock(g);
        // On success the clipboard owns the memory.
        SetClipboardData(format, Some(HANDLE(g.0))).map_err(|e| anyhow!("SetClipboardData: {e}"))?;
    }
    Ok(())
}

fn set_contents(items: &[(u32, Vec<u8>)]) -> Result<()> {
    let _c = Clipboard::open()?;
    unsafe { EmptyClipboard()? };
    for (f, bytes) in items {
        put(*f, bytes)?;
    }
    Ok(())
}

/// Whether the clipboard's text is still exactly `utf16` (what we put there).
/// (Not the sequence number: Windows bumps it itself when it synthesizes
/// the plain-text formats, which made the restore skip every time.)
fn still_ours(utf16: &[u8]) -> bool {
    let Ok(_c) = Clipboard::open() else { return false };
    let Ok(h) = (unsafe { GetClipboardData(CF_UNICODETEXT) }) else { return false };
    let g = HGLOBAL(h.0);
    let size = unsafe { GlobalSize(g) };
    let p = unsafe { GlobalLock(g) };
    if p.is_null() {
        return false;
    }
    let now = unsafe { std::slice::from_raw_parts(p as *const u8, size) };
    let same = now.len() >= utf16.len() && &now[..utf16.len()] == utf16;
    unsafe {
        let _ = GlobalUnlock(g);
    }
    same
}

/// Paste `text` into whatever has focus. Err: nothing was pasted (type it).
pub fn paste(text: &str, press_paste: impl FnOnce() -> Result<()>) -> Result<()> {
    let Some(saved) = save()? else { bail!("the clipboard holds an image or drawing that can't be restored") };
    let mut utf16: Vec<u8> = text.encode_utf16().chain(std::iter::once(0)).flat_map(|u| u.to_le_bytes()).collect();
    utf16.shrink_to_fit();
    // Keep it out of clipboard history and cloud clipboard.
    let exclude = unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    let no_history = unsafe { RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")) };
    let no_cloud = unsafe { RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")) };
    let zero = 0u32.to_le_bytes().to_vec();
    set_contents(&[(CF_UNICODETEXT, utf16.clone()), (exclude, zero.clone()), (no_history, zero.clone()), (no_cloud, zero)])?;
    let pressed = press_paste();
    // The app reads the clipboard when it handles Ctrl+V, not when it's sent.
    std::thread::sleep(Duration::from_millis(250));
    // Put the user's clipboard back, unless something else changed it since.
    if still_ours(&utf16) {
        if saved.is_empty() {
            let _c = Clipboard::open()?;
            unsafe { EmptyClipboard()? };
        } else {
            set_contents(&saved)?;
        }
    }
    pressed
}