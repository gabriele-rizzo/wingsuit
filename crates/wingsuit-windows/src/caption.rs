//! The live caption: a pill at the top centre of the screen showing what
//! Wingsuit hears while you talk, what it's doing, a question or a
//! confirmation it waits for, how to stop it, and how it ended.
//!
//! Its states, layout and colours are `wingsuit_core::look`'s, shared with
//! macOS (`wingsuit-macos/src/caption.rs`); text is Geist, bundled
//! (`assets/fonts`). Its background is a light or dark tint following the
//! system's theme (macOS blurs what's under it too; a per-pixel-alpha layered
//! window can't take Windows' backdrop blur). A click-through,
//! non-activating layered window on its own thread, like the glow. Text is drawn with GDI (grayscale
//! antialiasing) into a buffer and its luminance used as coverage over the
//! pill. Excluded from screen capture, so the vision brain's screenshots
//! never contain it.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, AddFontMemResourceEx, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DeleteDC, DeleteObject, FF_DONTCARE, FW_NORMAL, GetDC,
    GetTextExtentPoint32W, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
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
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use wingsuit_core::look::{self, Item, Layout, Rgb, Theme};

pub use wingsuit_core::look::CaptionKind;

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

/// Make Geist available to this process (once).
fn register_font() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        const GEIST: &[u8] = include_bytes!("../../../assets/fonts/Geist-Regular.ttf");
        let count = 0u32;
        unsafe {
            let _ = AddFontMemResourceEx(GEIST.as_ptr().cast(), GEIST.len() as u32, None, &count);
        }
    });
}

/// The system's theme (the taskbar's: SystemUsesLightTheme).
fn theme() -> Theme {
    if let Some(t) = wingsuit_core::look::theme_override() {
        return t;
    }
    let mut light = 0u32;
    let mut size = size_of::<u32>() as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut light as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if r.is_ok() && light != 0 { Theme::Light } else { Theme::Dark }
}

/// Geist, `size` px tall (em), for this DC.
fn ui_font(size: f32) -> HFONT {
    unsafe {
        CreateFontW(
            -size.round() as i32,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            FF_DONTCARE.0 as u32,
            w!("Geist"),
        )
    }
}

/// Signed distance from (`px`, `py`) to a rounded rectangle.
fn rounded(px: f32, py: f32, x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let qx = (px - cx).abs() - (w / 2.0 - r);
    let qy = (py - cy).abs() - (h / 2.0 - r);
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r
}

/// Premultiplied colour, 0..1 per channel and alpha.
#[derive(Clone, Copy, Default)]
struct Px(f32, f32, f32, f32);

impl Px {
    fn of(c: Rgb, a: f32) -> Self {
        let (r, g, b) = c.f32();
        Px(r * a, g * a, b * a, a)
    }

    /// `self` over `under`.
    fn over(self, under: Px) -> Px {
        let k = 1.0 - self.3;
        Px(self.0 + under.0 * k, self.1 + under.1 * k, self.2 + under.2 * k, self.3 + under.3 * k)
    }

    fn from_bgra(p: u32) -> Self {
        let f = |sh: u32| ((p >> sh) & 0xFF) as f32 / 255.0;
        Px(f(16), f(8), f(0), f(24))
    }

    fn bgra(self) -> u32 {
        let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
        (c(self.3) << 24) | (c(self.0) << 16) | (c(self.1) << 8) | c(self.2)
    }
}

struct Painter {
    hwnd: HWND,
    dc: HDC,
    bitmap: HGDIOBJ,
    old_bitmap: HGDIOBJ,
    font: HFONT,
    cap_font: HFONT,
    old_font: HGDIOBJ,
    pixels: *mut u32,
    /// Buffer size (the largest pill), physical px.
    bw: i32,
    bh: i32,
    scale: f32,
    screen_w: i32,
    shown: bool,
    /// The layout shown and what it was made from.
    laid_out: Option<(String, CaptionKind, Theme, Layout)>,
    theme: Theme,
    theme_checked: Option<Instant>,
}

impl Painter {
    fn new() -> Result<Self> {
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            register_font();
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
            let (bw, bh) = ((look::MAX_W as f32 * scale).ceil() as i32, (look::H as f32 * scale).ceil() as i32);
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
            let font = ui_font(look::FONT as f32 * scale);
            let cap_font = ui_font(look::CAP_FONT as f32 * scale);
            let old_font = SelectObject(dc, font.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x00FF_FFFF));
            Ok(Self {
                hwnd,
                dc,
                bitmap,
                old_bitmap,
                font,
                cap_font,
                old_font,
                pixels: bits.cast(),
                bw,
                bh,
                scale,
                screen_w: GetSystemMetrics(SM_CXSCREEN),
                shown: false,
                laid_out: None,
                theme: theme(),
                theme_checked: None,
            })
        }
    }

    /// Width and height of `s` in the selected font, px.
    fn extent(&self, s: &str) -> SIZE {
        let s: Vec<u16> = s.encode_utf16().collect();
        let mut size = SIZE::default();
        unsafe {
            let _ = GetTextExtentPoint32W(self.dc, &s, &mut size);
        }
        size
    }

    fn text_out(&self, x: i32, y: i32, s: &str) {
        let s: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            let _ = TextOutW(self.dc, x, y, &s);
        }
    }

    /// Draw the pill; returns its width in px.
    fn render(&mut self, text: &str, kind: CaptionKind, t: f32) -> i32 {
        let s = self.scale;
        if self.theme_checked.is_none_or(|c| c.elapsed() > Duration::from_secs(1)) {
            self.theme = theme();
            self.theme_checked = Some(Instant::now());
        }
        let theme = self.theme;
        if self.laid_out.as_ref().is_none_or(|(tx, k, th, _)| tx != text || *k != kind || *th != theme) {
            let layout = look::layout(kind, text, theme, &|x| self.extent(x).cx as f64 / s as f64);
            self.laid_out = Some((text.to_string(), kind, theme, layout));
        }
        let Some((_, _, _, layout)) = self.laid_out.clone() else { return 0 };
        let colors = theme.colors();
        let w = ((layout.w as f32 * s).round() as i32).min(self.bw);
        let h = self.bh;
        let px = unsafe { std::slice::from_raw_parts_mut(self.pixels, (self.bw * self.bh) as usize) };
        px.fill(0);
        // Text first, white on black: its luminance is the coverage. Each
        // item's colour by where it is across.
        let mut inks: Vec<(i32, i32, Rgb)> = Vec::new();
        let (mut caps, mut glyph) = (Vec::new(), None);
        for p in &layout.items {
            let (x0, x1) = ((p.x as f32 * s).round() as i32, ((p.x + p.w) as f32 * s).round() as i32);
            match &p.item {
                Item::Text(tx, c) => {
                    let size = self.extent(tx);
                    self.text_out(x0, (h - size.cy) / 2, tx);
                    inks.push((x0, x1 + 2, *c));
                }
                Item::Cap(label) => {
                    unsafe { SelectObject(self.dc, self.cap_font.into()) };
                    let size = self.extent(label);
                    self.text_out(x0 + (x1 - x0 - size.cx) / 2, (h - size.cy) / 2, label);
                    unsafe { SelectObject(self.dc, self.font.into()) };
                    inks.push((x0, x1, colors.cap_text));
                    caps.push((x0 as f32, (x1 - x0) as f32));
                }
                Item::Glyph(g) => glyph = Some((*g, x0)),
            }
        }
        let glyph = glyph.map(|(g, x0)| {
            let (gw, gh, gpx) = look::paint_glyph(g, t, s);
            (x0, (h - gh as i32) / 2, gw as i32, gh as i32, gpx)
        });
        let (fw, fh) = (w as f32, h as f32);
        let radius = fh / 2.0;
        let (cap_h, cap_r) = (look::CAP_H as f32 * s, look::CAP_R as f32 * s);
        let cap_y = (fh - cap_h) / 2.0;
        for y in 0..h {
            for x in 0..w {
                let i = (y * self.bw + x) as usize;
                let text_cov = (px[i] & 0xFF) as f32 / 255.0;
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                // The pill.
                let cov = (0.5 - rounded(fx, fy, 0.0, 0.0, fw, fh, radius)).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    px[i] = 0;
                    continue;
                }
                let mut c = Px::of(colors.solid.0, colors.solid.1 * cov);
                // Key caps.
                for (cx, cw) in &caps {
                    let o = (0.5 - rounded(fx, fy, *cx, cap_y, *cw, cap_h, cap_r)).clamp(0.0, 1.0);
                    if o > 0.0 {
                        c = Px::of(colors.cap.0, colors.cap.1 * o * cov).over(c);
                    }
                }
                // The glyph.
                if let Some((gx, gy, gw, gh, gpx)) = &glyph
                    && (*gx..gx + gw).contains(&x)
                    && (*gy..gy + gh).contains(&y)
                {
                    c = Px::from_bgra(gpx[((y - gy) * gw + x - gx) as usize]).over(c);
                }
                if text_cov > 0.0
                    && let Some((_, _, ink)) = inks.iter().find(|(a, b, _)| (*a..*b).contains(&x))
                {
                    c = Px::of(*ink, text_cov).over(c);
                }
                px[i] = c.bgra();
            }
        }
        w
    }

    fn present(&mut self, w: i32, alpha: f32) {
        let top = (look::TOP as f32 * self.scale) as i32;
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
        // What's on screen (no need to draw again while it's still).
        let mut drawn: Option<(String, CaptionKind, i32)> = None;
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
            // Anything else queued too: only the latest text matters.
            for c in cmd.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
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
                drawn = None;
                continue;
            }
            let w = match &drawn {
                Some((t, k, w)) if *t == text && *k == kind && !kind.animated() => *w,
                _ => self.render(&text, kind, start.elapsed().as_secs_f32()),
            };
            drawn = Some((text.clone(), kind, w));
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
            let _ = DeleteObject(self.cap_font.into());
            SelectObject(self.dc, self.old_bitmap);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
