//! The activation glow: dithered, iridescent halftone dots around the screen
//! edges. It sweeps in from the edges when Wingsuit starts listening,
//! breathes while you talk, shimmers while it works, and fades away.
//!
//! Four click-through layered windows (one per edge) are drawn on the CPU:
//! dot sizes are computed per grid cell, so a frame costs about a millisecond.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, ULW_ALPHA,
    UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};
use windows::core::w;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlowMode {
    Off,
    /// The user is talking: a calm breathing glow.
    Listening,
    /// Wingsuit is acting: a faster shimmer running around the edges.
    Working,
    /// Still listening for a follow-up: a faint, slow glow.
    Ready,
    /// One wave in from the edges ("Hey Wingsuit" was heard), then off by
    /// itself after [`RIPPLE`].
    Ripple,
}

/// How long a ripple takes to travel in and fade.
pub const RIPPLE: Duration = Duration::from_millis(950);

/// Handle to the glow thread.
pub struct Glow {
    tx: Sender<Option<GlowMode>>,
    thread: Option<JoinHandle<()>>,
}

impl Glow {
    pub fn start() -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("wingsuit-glow".into()).spawn(move || match Painter::new() {
            Ok(p) => {
                let _ = ready_tx.send(Ok(()));
                p.run(rx);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        })?;
        ready_rx.recv().context("glow thread died")??;
        Ok(Self { tx, thread: Some(thread) })
    }

    pub fn set(&self, mode: GlowMode) {
        let _ = self.tx.send(Some(mode));
    }
}

impl Drop for Glow {
    fn drop(&mut self) {
        let _ = self.tx.send(None);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// One edge window and its pixels.
struct Strip {
    hwnd: HWND,
    dc: HDC,
    bitmap: HGDIOBJ,
    old: HGDIOBJ,
    pixels: *mut u32,
    /// Position and size on screen.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    shown: bool,
}

impl Strip {
    fn new(hinstance: HINSTANCE, x: i32, y: i32, w: i32, h: i32) -> Result<Self> {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("WingsuitGlow"),
                w!(""),
                WS_POPUP,
                x,
                y,
                w,
                h,
                None,
                None,
                Some(hinstance),
                None,
            )?;
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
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
            let old = SelectObject(dc, bitmap);
            Ok(Self { hwnd, dc, bitmap, old, pixels: bits.cast(), x, y, w, h, shown: false })
        }
    }

    fn present(&mut self, alpha: f32) {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let dst = POINT { x: self.x, y: self.y };
        let size = SIZE { cx: self.w, cy: self.h };
        let src = POINT { x: 0, y: 0 };
        unsafe {
            let _ = UpdateLayeredWindow(self.hwnd, None, Some(&dst), Some(&size), Some(self.dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
            if !self.shown {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.shown = true;
            }
        }
    }

    /// Back to the very top: the taskbar and other topmost windows can rise
    /// above us when they're clicked or refresh.
    fn raise(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos};
        unsafe {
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
}

impl Drop for Strip {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

struct Painter {
    strips: Vec<Strip>,
    sw: i32,
    sh: i32,
    /// Glow depth from the edge, px.
    depth: f32,
    /// Halftone cell size, px.
    cell: i32,
}

/// Iridescent palette, cycled around the screen.
const PALETTE: [(f32, f32, f32); 6] = [
    (139.0, 92.0, 246.0),  // violet
    (59.0, 130.0, 246.0),  // blue
    (34.0, 211.0, 238.0),  // cyan
    (52.0, 211.0, 153.0),  // green
    (251.0, 146.0, 60.0),  // orange
    (236.0, 72.0, 153.0),  // pink
];

fn palette(h: f32) -> (f32, f32, f32) {
    let h = h.rem_euclid(1.0) * PALETTE.len() as f32;
    let i = h.floor() as usize % PALETTE.len();
    let j = (i + 1) % PALETTE.len();
    let t = h - h.floor();
    let t = t * t * (3.0 - 2.0 * t);
    let (a, b) = (PALETTE[i], PALETTE[j]);
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

/// Cheap per-cell hash in 0..1, for the dither.
fn hash(x: i32, y: i32) -> f32 {
    let mut h = (x as u32).wrapping_mul(374_761_393) ^ (y as u32).wrapping_mul(668_265_263);
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    (h ^ (h >> 16)) as f32 / u32::MAX as f32
}

impl Painter {
    fn new() -> Result<Self> {
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinstance, lpszClassName: w!("WingsuitGlow"), ..Default::default() };
            RegisterClassW(&class);
            let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            // Probe DPI with a throwaway strip.
            let probe = Strip::new(hinstance, 0, 0, 1, 1)?;
            let scale = GetDpiForWindow(probe.hwnd).max(96) as f32 / 96.0;
            drop(probe);
            let depth = (64.0 * scale).round();
            let t = depth as i32;
            let cell = (6.0 * scale).round().max(4.0) as i32;
            let strips = vec![
                Strip::new(hinstance, 0, 0, sw, t)?,
                Strip::new(hinstance, 0, sh - t, sw, t)?,
                Strip::new(hinstance, 0, t, t, sh - 2 * t)?,
                Strip::new(hinstance, sw - t, t, t, sh - 2 * t)?,
            ];
            Ok(Self { strips, sw, sh, depth, cell })
        }
    }

    fn run(mut self, rx: Receiver<Option<GlowMode>>) {
        let mut mode = GlowMode::Off;
        let mut alpha = 0.0f32;
        let mut activated_at = Instant::now();
        let start = Instant::now();
        let mut prev = Instant::now();
        let mut energy = 0.0f32; // eases between listening (calm) and working (lively)
        let mut last_raise = Instant::now() - Duration::from_secs(1);
        let mut ripple_at: Option<Instant> = None;
        loop {
            // Idle: block until something happens.
            if mode == GlowMode::Off && alpha <= 0.0 {
                match rx.recv() {
                    Ok(Some(m)) => {
                        if m != GlowMode::Off {
                            activated_at = Instant::now();
                        }
                        if m == GlowMode::Ripple {
                            ripple_at = Some(Instant::now());
                        }
                        mode = m;
                    }
                    _ => return,
                }
                prev = Instant::now();
            }
            loop {
                match rx.try_recv() {
                    Ok(Some(m)) => {
                        if mode == GlowMode::Off && m != GlowMode::Off {
                            activated_at = Instant::now();
                        }
                        if m == GlowMode::Ripple {
                            ripple_at = Some(Instant::now());
                        }
                        mode = m;
                    }
                    Ok(None) | Err(mpsc::TryRecvError::Disconnected) => return,
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            let now = Instant::now();
            let dt = now.duration_since(prev).as_secs_f32().min(0.05);
            prev = now;
            // A ripple ends by itself: hide at once (it has already faded).
            let ripple = match (mode, ripple_at) {
                (GlowMode::Ripple, Some(at)) if now.duration_since(at) < RIPPLE => Some(now.duration_since(at).as_secs_f32() / RIPPLE.as_secs_f32()),
                (GlowMode::Ripple, _) => {
                    mode = GlowMode::Off;
                    ripple_at = None;
                    alpha = 0.0;
                    None
                }
                _ => None,
            };
            let target_alpha = match mode {
                GlowMode::Off => 0.0,
                GlowMode::Ripple => {
                    alpha = 1.0;
                    1.0
                }
                GlowMode::Ready => 0.4,
                _ => 1.0,
            };
            let speed = if mode == GlowMode::Off { 2.2 } else { 5.0 };
            // Ease (not linear) so Listening <-> Working <-> Ready blend smoothly.
            alpha += (target_alpha - alpha) * (1.0 - (-dt * speed * 1.6).exp());
            if (target_alpha - alpha).abs() < 0.004 {
                alpha = target_alpha;
            }
            let target_energy = if mode == GlowMode::Working { 1.0 } else { 0.0 };
            energy += (target_energy - energy) * (1.0 - (-dt * 3.0).exp());

            if alpha <= 0.0 {
                for s in &mut self.strips {
                    s.hide();
                }
                continue;
            }
            let t = start.elapsed().as_secs_f32();
            let sweep = (now.duration_since(activated_at).as_secs_f32() / 0.55).min(1.0);
            self.paint(t, sweep, energy, ripple);
            let raise = last_raise.elapsed() > Duration::from_millis(250);
            for s in &mut self.strips {
                s.present(alpha);
                if raise {
                    s.raise();
                }
            }
            if raise {
                last_raise = Instant::now();
            }
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }.is_err() {
                match rx.recv_timeout(Duration::from_millis(16)) {
                    Ok(Some(m)) => mode = m,
                    Ok(None) | Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        }
    }

    /// Intensity (0..1) of the glow at a screen point.
    fn intensity(&self, gx: f32, gy: f32, t: f32, sweep: f32, energy: f32, ripple: Option<f32>) -> (f32, f32) {
        let (w, h) = (self.sw as f32, self.sh as f32);
        let (dt, db, dl, dr) = (gy, h - 1.0 - gy, gx, w - 1.0 - gx);
        let d = dt.min(db).min(dl).min(dr);
        // Position along the perimeter (0..1), clockwise from the top-left.
        let p = 2.0 * (w + h);
        let u = if d == dt {
            gx / p
        } else if d == dr {
            (w + gy) / p
        } else if d == db {
            (w + h + (w - gx)) / p
        } else {
            (2.0 * w + h + (h - gy)) / p
        };
        let depth = self.depth;
        // A ripple: only at the top, centred, about a third of the screen wide
        // (it will sit behind the live status there). One band runs down
        // from the top edge, fading as it goes, with a faint wake behind it.
        if let Some(p) = ripple {
            let half_width = w * 0.17;
            let across = (gx - w / 2.0) / half_width;
            if across.abs() >= 1.6 {
                return (0.0, u);
            }
            let mask = (-across * across * 1.4).exp();
            let ease = 1.0 - (1.0 - p).powi(3);
            // Shallower towards its sides: a dome hanging from the top.
            let reach = depth * (1.0 - 0.35 * across.abs().min(1.0));
            let r = reach * (0.06 + 0.9 * ease);
            let fade = 1.0 - p * p;
            let band = (-((dt - r) / (depth * 0.34)).powi(2)).exp();
            let wake = if dt < r { 0.85 * (-dt / (depth * 0.5)).exp() * (1.0 - p * 0.7) } else { 0.0 };
            // Hue across the dome, like the tray icon's halo around its dot.
            return (((band * 1.25 + wake) * fade * mask).min(1.0), 0.5 + across * 0.18);
        }
        // Sweep in from the edges: the reachable depth grows, with a brighter front.
        let reach = depth * (0.25 + 0.75 * sweep);
        let front = if sweep < 1.0 { (-((d - reach) / (depth * 0.15)).powi(2)).exp() * (1.0 - sweep) * 0.8 } else { 0.0 };
        let falloff = (-d / (depth * 0.32)).exp() * if d < reach { 1.0 } else { (-(d - reach) / (depth * 0.08)).exp() };
        // Calm breathing that turns into running bands while working.
        let breathe = 0.78 + 0.22 * (t * 2.4 + u * std::f32::consts::TAU * 2.0).sin();
        let bands = 0.55 + 0.45 * ((u * 5.0 - t * 1.1) * std::f32::consts::TAU).sin();
        let wave = breathe * (1.0 - energy) + bands * energy;
        ((falloff * wave + front).min(1.0), u)
    }

    fn paint(&mut self, t: f32, sweep: f32, energy: f32, ripple: Option<f32>) {
        let cell = self.cell;
        let half = cell as f32 * 0.5;
        // Dot coverage table: distance of each in-cell offset from the cell centre.
        let mut offsets = vec![0.0f32; (cell * cell) as usize];
        for y in 0..cell {
            for x in 0..cell {
                let (dx, dy) = (x as f32 + 0.5 - half, y as f32 + 0.5 - half);
                offsets[(y * cell + x) as usize] = (dx * dx + dy * dy).sqrt();
            }
        }
        let hue_shift = t * 0.05;
        let mut strips = std::mem::take(&mut self.strips);
        for s in &mut strips {
            let px = unsafe { std::slice::from_raw_parts_mut(s.pixels, (s.w * s.h) as usize) };
            // Per-cell radius and colour, aligned to a global grid so the strips meet seamlessly.
            let cx0 = s.x.div_euclid(cell);
            let cy0 = s.y.div_euclid(cell);
            let cx1 = (s.x + s.w - 1).div_euclid(cell);
            let cy1 = (s.y + s.h - 1).div_euclid(cell);
            let cols = (cx1 - cx0 + 1) as usize;
            let rows = (cy1 - cy0 + 1) as usize;
            let mut cells = vec![(0.0f32, 0u32); cols * rows];
            for r in 0..rows {
                for c in 0..cols {
                    let (gcx, gcy) = (cx0 + c as i32, cy0 + r as i32);
                    let (gx, gy) = (gcx as f32 * cell as f32 + half, gcy as f32 * cell as f32 + half);
                    let (i, u) = self.intensity(gx, gy, t, sweep, energy, ripple);
                    if ripple.is_some() && i <= 0.0 {
                        cells[r * cols + c] = (0.0, 0);
                        continue;
                    }
                    // Dither: jitter each dot a little so the field shimmers like film grain.
                    let i = (i * (0.82 + 0.36 * hash(gcx, gcy + (t * 6.0) as i32))).min(1.0);
                    // Skinny dots: at most ~55% of the cell, so the grid stays airy.
                    // The ripple's dots match the tray icon's halo: small, and
                    // at least half opaque where they show at all.
                    let (radius, a) = if ripple.is_some() {
                        (half * 0.5 * i.sqrt(), (0.55 + 0.45 * i).min(1.0))
                    } else {
                        (half * 0.55 * i.sqrt(), (0.35 + 0.65 * i).min(1.0))
                    };
                    let (rr, gg, bb) = palette(u * 2.0 + hue_shift + (gcy as f32) * 0.002);
                    let col = ((a * 255.0) as u32) << 24 | (((rr * a) as u32) << 16) | (((gg * a) as u32) << 8) | (bb * a) as u32;
                    cells[r * cols + c] = (radius, col);
                }
            }
            for y in 0..s.h {
                let gy = s.y + y;
                let r = (gy.div_euclid(cell) - cy0) as usize;
                let oy = gy.rem_euclid(cell);
                for x in 0..s.w {
                    let gx = s.x + x;
                    let c = (gx.div_euclid(cell) - cx0) as usize;
                    let ox = gx.rem_euclid(cell);
                    let (radius, col) = cells[r * cols + c];
                    let d = offsets[(oy * cell + ox) as usize];
                    let cov = (radius - d + 0.5).clamp(0.0, 1.0);
                    px[(y * s.w + x) as usize] = if cov <= 0.0 {
                        0
                    } else if cov >= 1.0 {
                        col
                    } else {
                        // scale premultiplied channels by coverage
                        let a = ((col >> 24) as f32 * cov) as u32;
                        let rch = (((col >> 16) & 0xFF) as f32 * cov) as u32;
                        let gch = (((col >> 8) & 0xFF) as f32 * cov) as u32;
                        let bch = ((col & 0xFF) as f32 * cov) as u32;
                        a << 24 | rch << 16 | gch << 8 | bch
                    };
                }
            }
        }
        self.strips = strips;
    }
}
