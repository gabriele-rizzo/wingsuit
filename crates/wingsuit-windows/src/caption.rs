//! The live caption: a small pill at the top centre of the screen showing
//! what Wingsuit hears while you talk (partials, then the final sentence),
//! a question it asks, and nothing otherwise.
//!
//! A click-through, non-activating layered window on its own thread, like
//! the glow. Text is drawn with GDI (grayscale antialiasing) into a buffer and
//! its luminance used as coverage over the pill. Excluded from screen capture,
//! so the vision brain's screenshots never contain it.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DeleteDC, DeleteObject, FF_DONTCARE, FW_MEDIUM, GetDC, GetTextExtentPoint32W,
    HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW, RegisterClassW,
    SM_CXSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

/// What the caption is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionKind {
    /// Still hearing: the text may change (dimmer, the dot shimmers).
    Partial,
    /// The sentence as heard (white).
    Heard,
    /// Heard and being carried out (white, the dot shimmers).
    Working,
    /// A question from Wingsuit (warm).
    Asking,
}

enum Cmd {
    Show(String, CaptionKind),
    /// Fade out after this long (cancelled by the next Show).
    HideAfter(Duration),
    Quit,
}

/// Handle to the caption thread.
pub struct Caption {
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

impl Caption {
    pub fn start() -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("wingsuit-caption".into()).spawn(move || match Painter::new() {
            Ok(p) => {
                let _ = ready_tx.send(Ok(()));
                p.run(rx);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        })?;
        ready_rx.recv().context("caption thread died")??;
        Ok(Self { tx, thread: Some(thread) })
    }

    pub fn show(&self, text: &str, kind: CaptionKind) {
        let _ = self.tx.send(Cmd::Show(text.to_string(), kind));
    }

    pub fn hide_after(&self, delay: Duration) {
        let _ = self.tx.send(Cmd::HideAfter(delay));
    }
}

impl Drop for Caption {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// The glow's palette, for the dot.
const PALETTE: [(f32, f32, f32); 6] =
    [(139.0, 92.0, 246.0), (59.0, 130.0, 246.0), (34.0, 211.0, 238.0), (52.0, 211.0, 153.0), (251.0, 146.0, 60.0), (236.0, 72.0, 153.0)];

fn palette(h: f32) -> (f32, f32, f32) {
    let h = h.rem_euclid(1.0) * PALETTE.len() as f32;
    let i = h.floor() as usize % PALETTE.len();
    let j = (i + 1) % PALETTE.len();
    let t = h - h.floor();
    let t = t * t * (3.0 - 2.0 * t);
    let (a, b) = (PALETTE[i], PALETTE[j]);
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

struct Painter {
    hwnd: HWND,
    dc: HDC,
    bitmap: HGDIOBJ,
    old_bitmap: HGDIOBJ,
    font: HFONT,
    old_font: HGDIOBJ,
    pixels: *mut u32,
    /// Buffer size (the largest pill), physical px.
    bw: i32,
    bh: i32,
    scale: f32,
    screen_w: i32,
    shown: bool,
}

impl Painter {
    fn new() -> Result<Self> {
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinstance, lpszClassName: w!("WingsuitCaption"), ..Default::default() };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("WingsuitCaption"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinstance),
                None,
            )?;
            // Not in screenshots (the vision brain's included). Development:
            // WINGSUIT_CAPTION_CAPTURABLE=1 keeps it visible to captures.
            if std::env::var_os("WINGSUIT_CAPTION_CAPTURABLE").is_none() {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            let (bw, bh) = ((760.0 * scale) as i32, (44.0 * scale) as i32);
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: bw,
                    biHeight: -bh,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let dib = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let bitmap: HGDIOBJ = dib.into();
            let old_bitmap = SelectObject(dc, bitmap);
            let font = CreateFontW(
                -(15.0 * scale).round() as i32,
                0,
                0,
                0,
                FW_MEDIUM.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                FF_DONTCARE.0 as u32,
                w!("Segoe UI Variable Text"),
            );
            let old_font = SelectObject(dc, font.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x00FF_FFFF));
            Ok(Self { hwnd, dc, bitmap, old_bitmap, font, old_font, pixels: bits.cast(), bw, bh, scale, screen_w: GetSystemMetrics(SM_CXSCREEN), shown: false })
        }
    }

    fn text_width(&self, s: &[u16]) -> i32 {
        let mut size = SIZE::default();
        unsafe {
            let _ = GetTextExtentPoint32W(self.dc, s, &mut size);
        }
        size.cx
    }

    /// The text that fits in `max` px: the end of it, with "…" in front.
    fn fit(&self, text: &str, max: i32) -> Vec<u16> {
        let all: Vec<u16> = text.encode_utf16().collect();
        if self.text_width(&all) <= max {
            return all;
        }
        let words: Vec<&str> = text.split(' ').collect();
        for start in 1..words.len() {
            let s: Vec<u16> = format!("…{}", words[start..].join(" ")).encode_utf16().collect();
            if self.text_width(&s) <= max {
                return s;
            }
        }
        // One huge word: its last characters.
        let chars: Vec<char> = text.chars().collect();
        for start in 1..chars.len() {
            let s: Vec<u16> = format!("…{}", chars[start..].iter().collect::<String>()).encode_utf16().collect();
            if self.text_width(&s) <= max {
                return s;
            }
        }
        Vec::new()
    }

    /// Draw the pill with `text`; returns its width.
    fn render(&mut self, text: &str, kind: CaptionKind, t: f32) -> i32 {
        let s = self.scale;
        let (pad, dot_r, gap) = ((16.0 * s) as i32, 3.5 * s, (10.0 * s) as i32);
        let max_text = self.bw - 2 * pad - (2.0 * dot_r) as i32 - gap;
        let placeholder = text.trim().is_empty();
        let shown = if placeholder { "Listening…".to_string() } else { text.trim().to_string() };
        let line = self.fit(&shown, max_text);
        let tw = self.text_width(&line);
        let w = (2 * pad + (2.0 * dot_r) as i32 + gap + tw).min(self.bw).max((120.0 * s) as i32);
        let h = self.bh;
        let px = unsafe { std::slice::from_raw_parts_mut(self.pixels, (self.bw * self.bh) as usize) };
        px.fill(0);
        // Text first, white on black: its luminance is the coverage.
        let tx = pad + (2.0 * dot_r) as i32 + gap;
        let mut size = SIZE::default();
        unsafe {
            let _ = GetTextExtentPoint32W(self.dc, &line, &mut size);
            let _ = TextOutW(self.dc, tx, (h - size.cy) / 2, &line);
        }
        let text_alpha = match (kind, placeholder) {
            (_, true) => 0.45,
            (CaptionKind::Partial, _) => 0.72,
            _ => 1.0,
        };
        let text_rgb = if kind == CaptionKind::Asking { (253.0, 230.0, 138.0) } else { (250.0, 250.0, 250.0) };
        let dot_rgb = match kind {
            CaptionKind::Heard => (250.0, 250.0, 250.0),
            CaptionKind::Asking => (253.0, 230.0, 138.0),
            _ => palette(t * 0.35),
        };
        let (dcx, dcy) = (pad as f32 + dot_r, h as f32 / 2.0);
        let radius = h as f32 / 2.0;
        let bg = (11.0f32, 11.0f32, 13.0f32, 0.92f32);
        for y in 0..h {
            for x in 0..w {
                let i = (y * self.bw + x) as usize;
                let cov_text = (px[i] & 0xFF) as f32 / 255.0 * text_alpha;
                // Pill: rounded rectangle (a stadium), 1 px antialiased edge.
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let cx = fx.clamp(radius, w as f32 - radius);
                let d = ((fx - cx).powi(2) + (fy - radius).powi(2)).sqrt();
                let cov_pill = (radius - d + 0.5).clamp(0.0, 1.0);
                if cov_pill <= 0.0 {
                    px[i] = 0;
                    continue;
                }
                let dd = ((fx - dcx).powi(2) + (fy - dcy).powi(2)).sqrt();
                let cov_dot = (dot_r - dd + 0.5).clamp(0.0, 1.0);
                // Straight colour: background, then the dot, then the text over it.
                let (mut r, mut g, mut b) = (bg.0, bg.1, bg.2);
                let mix = |c: (f32, f32, f32), k: f32, r: &mut f32, g: &mut f32, b: &mut f32| {
                    *r += (c.0 - *r) * k;
                    *g += (c.1 - *g) * k;
                    *b += (c.2 - *b) * k;
                };
                mix(dot_rgb, cov_dot, &mut r, &mut g, &mut b);
                mix(text_rgb, cov_text, &mut r, &mut g, &mut b);
                let a = bg.3 + (1.0 - bg.3) * cov_text.max(cov_dot);
                let a = a * cov_pill;
                px[i] = ((a * 255.0) as u32) << 24 | ((r * a) as u32) << 16 | ((g * a) as u32) << 8 | (b * a) as u32;
            }
        }
        w
    }

    fn present(&mut self, w: i32, alpha: f32) {
        let top = (14.0 * self.scale) as i32;
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0) as u8, AlphaFormat: AC_SRC_ALPHA as u8 };
        let dst = POINT { x: (self.screen_w - w) / 2, y: top };
        let size = SIZE { cx: w, cy: self.bh };
        let src = POINT { x: 0, y: 0 };
        unsafe {
            let _ = UpdateLayeredWindow(self.hwnd, None, Some(&dst), Some(&size), Some(self.dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
            if !self.shown {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.shown = true;
            }
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    fn hide(&mut self) {
        if self.shown {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.shown = false;
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        let start = Instant::now();
        let mut text = String::new();
        let mut kind = CaptionKind::Partial;
        let mut visible = false;
        let mut alpha = 0.0f32;
        let mut hide_at: Option<Instant> = None;
        let mut prev = Instant::now();
        loop {
            let animating = visible || alpha > 0.0;
            let cmd = if animating {
                match rx.recv_timeout(Duration::from_millis(16)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return,
                }
            };
            match cmd {
                Some(Cmd::Show(t, k)) => {
                    text = t;
                    kind = k;
                    visible = true;
                    hide_at = None;
                }
                Some(Cmd::HideAfter(d)) => hide_at = Some(Instant::now() + d),
                Some(Cmd::Quit) => return,
                None => {}
            }
            // Drain anything else queued: only the latest text matters.
            while let Ok(c) = rx.try_recv() {
                match c {
                    Cmd::Show(t, k) => {
                        text = t;
                        kind = k;
                        visible = true;
                        hide_at = None;
                    }
                    Cmd::HideAfter(d) => hide_at = Some(Instant::now() + d),
                    Cmd::Quit => return,
                }
            }
            if hide_at.is_some_and(|t| Instant::now() >= t) {
                visible = false;
                hide_at = None;
            }
            let now = Instant::now();
            let dt = now.duration_since(prev).as_secs_f32().min(0.05);
            prev = now;
            let target = if visible { 1.0 } else { 0.0 };
            alpha += (target - alpha) * (1.0 - (-dt * 14.0).exp());
            if (target - alpha).abs() < 0.01 {
                alpha = target;
            }
            if alpha <= 0.0 {
                self.hide();
                continue;
            }
            let w = self.render(&text, kind, start.elapsed().as_secs_f32());
            self.present(w, alpha);
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old_font);
            let _ = DeleteObject(self.font.into());
            SelectObject(self.dc, self.old_bitmap);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

