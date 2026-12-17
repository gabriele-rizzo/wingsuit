//! The agent's cursor: a translucent, animated circle that glides to whatever
//! the agent is looking at, pulses when it acts, and fades out when idle.
//!
//! While it is visible the real mouse cursor is hidden (system cursors swapped
//! for a blank one) so there is only ever one pointer on screen. Moving the
//! mouse yourself hands control back: the circle fades and your cursor returns.
//!
//! The system cursors are restored when the overlay fades out, when it is
//! dropped, on Ctrl+C and on panic. If the process is killed hard, run
//! `wingsuit restore-cursor` (or sign out) to get the cursor back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BitBlt, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCursor, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, MSG, OCR_APPSTARTING,
    OCR_CROSS, OCR_HAND, OCR_IBEAM, OCR_NO, OCR_NORMAL, OCR_SIZEALL, OCR_SIZENESW, OCR_SIZENS, OCR_SIZENWSE, OCR_SIZEWE,
    OCR_UP, OCR_WAIT, PM_REMOVE, PeekMessageW, RegisterClassW, SPI_SETCURSORS, SW_SHOWNOACTIVATE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetSystemCursor, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, ShowWindow, SystemParametersInfoW, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

/// Size of a ripple window at 96 DPI (room for the wave).
const BASE_SIZE: i32 = 104;
/// Size of the dot window at 96 DPI.
const DOT_BASE: i32 = 28;
/// Ripples that can play at once (each keeps fading where it started while the
/// dot moves on).
const RIPPLE_POOL: usize = 3;
/// Ripple length.
const RIPPLE: f32 = 0.6;
/// Fade out after this long without a new target.
const IDLE_AFTER: Duration = Duration::from_millis(1600);
/// Fallback frame time when compositor sync isn't available.
const FRAME: Duration = Duration::from_millis(8);
/// Spring stiffness (rad/s) of the glide; critically damped, settles in ~250 ms.
const OMEGA: f32 = 18.0;
/// While hidden the loop sleeps on the command channel, waking this often only
/// to drain the window messages (broadcasts like WM_SETTINGCHANGE wait on us).
const IDLE_PUMP: Duration = Duration::from_millis(500);

static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// One ripple's lifecycle. Its clock only starts once the background under it
/// has been captured, so the wave never pops in late.
#[derive(Clone, Copy, PartialEq)]
enum Ripple {
    Idle,
    /// Waiting for the screen patch under it (since `Instant`).
    Capturing(Instant),
    /// Animating since `Instant`.
    Running(Instant),
}

enum Cmd {
    Look(i32, i32),
    Idle,
    Quit,
}

/// Handle to the overlay thread. Dropping it fades the circle out, restores
/// the cursor and joins the thread.
pub struct Overlay {
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

impl Overlay {
    pub fn start() -> Result<Self> {
        install_safety_nets();
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("wingsuit-overlay".into())
            .spawn(move || match Painter::new() {
                Ok(p) => {
                    let _ = ready_tx.send(Ok(()));
                    p.run(rx);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx.recv().context("overlay thread died")??;
        Ok(Self { tx, thread: Some(thread) })
    }

    /// Glide to a screen point (physical pixels) and pulse there.
    pub fn look_at(&self, x: i32, y: i32) {
        let _ = self.tx.send(Cmd::Look(x, y));
    }

    /// Start fading out now instead of waiting for the idle timeout.
    pub fn idle(&self) {
        let _ = self.tx.send(Cmd::Idle);
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        restore_system_cursor();
    }
}

/// Put the user's cursors back (reloads the current cursor scheme).
pub fn restore_system_cursor() {
    unsafe {
        let _ = SystemParametersInfoW(SPI_SETCURSORS, 0, None, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    CURSOR_HIDDEN.store(false, Ordering::SeqCst);
}

fn hide_system_cursor() {
    if CURSOR_HIDDEN.swap(true, Ordering::SeqCst) {
        return;
    }
    // 32x32 monochrome cursor: AND mask all 1s (keep screen), XOR all 0s = invisible.
    let and = [0xFFu8; 128];
    let xor = [0u8; 128];
    for id in [
        OCR_NORMAL, OCR_IBEAM, OCR_HAND, OCR_WAIT, OCR_APPSTARTING, OCR_CROSS, OCR_UP, OCR_SIZEALL, OCR_SIZENWSE,
        OCR_SIZENESW, OCR_SIZEWE, OCR_SIZENS, OCR_NO,
    ] {
        unsafe {
            // SetSystemCursor takes ownership, so each id needs its own copy.
            if let Ok(blank) = CreateCursor(None, 0, 0, 32, 32, and.as_ptr().cast(), xor.as_ptr().cast()) {
                let _ = SetSystemCursor(blank, id);
            }
        }
    }
}

fn install_safety_nets() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_system_cursor();
            prev(info);
        }));
        unsafe extern "system" fn on_ctrl(_: u32) -> windows::core::BOOL {
            restore_system_cursor();
            false.into() // let the default handler end the process
        }
        unsafe {
            let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl), true);
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// A 32-bit top-down DIB selected into its own memory DC.
struct Surface {
    dc: HDC,
    bitmap: HGDIOBJ,
    old: HGDIOBJ,
    pixels: *mut u32,
}

impl Surface {
    fn new(size: i32) -> Result<Self> {
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size,
                    biHeight: -size, // top-down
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
            Ok(Self { dc, bitmap, old, pixels: bits.cast() })
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Top-left to capture (None = sleep), and the condvar that wakes the grabber.
type Want = (Mutex<Option<(i32, i32)>>, Condvar);

/// Latest patch, capture counter, and where it was captured.
type Patch = (Vec<u32>, u64, (i32, i32));

/// Grabs the screen under the overlay on its own thread while a ripple runs.
/// A screen BitBlt costs ~7 ms (GPU readback), so doing it in the render loop
/// would drop frames; the render loop just uses the latest patch.
struct Grabber {
    /// Top-left of the patch to capture, or None when idle. The thread sleeps
    /// on the condvar while it's None instead of polling.
    want: Arc<Want>,
    /// Latest captured patch (BGRA, top-down), a counter bumped per capture,
    /// and the top-left it was captured at.
    latest: Arc<Mutex<Patch>>,
    stop: Arc<AtomicBool>,
}

impl Grabber {
    fn start(size: i32) -> Self {
        let want = Arc::new((Mutex::new(None::<(i32, i32)>), Condvar::new()));
        let latest: Arc<Mutex<Patch>> = Arc::new(Mutex::new((vec![0u32; (size * size) as usize], 0, (i32::MIN, i32::MIN))));
        let stop = Arc::new(AtomicBool::new(false));
        let (w, l, s) = (want.clone(), latest.clone(), stop.clone());
        let _ = std::thread::Builder::new().name("wingsuit-overlay-grab".into()).spawn(move || {
            unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let Ok(surface) = Surface::new(size) else { return };
            let n = (size * size) as usize;
            loop {
                let (x, y) = {
                    let mut at = w.0.lock().unwrap();
                    loop {
                        if s.load(Ordering::Relaxed) {
                            return;
                        }
                        if let Some(p) = *at {
                            break p;
                        }
                        at = w.1.wait(at).unwrap();
                    }
                };
                let started = Instant::now();
                let ok = unsafe {
                    let screen = GetDC(None);
                    let ok = BitBlt(surface.dc, 0, 0, size, size, Some(screen), x, y, SRCCOPY).is_ok();
                    ReleaseDC(None, screen);
                    ok
                };
                if ok {
                    let px = unsafe { std::slice::from_raw_parts(surface.pixels, n) };
                    let mut g = l.lock().unwrap();
                    g.0.copy_from_slice(px);
                    g.1 += 1;
                    g.2 = (x, y);
                }
                // ~60 captures/s is plenty for a 0.6 s effect; capturing flat out
                // makes the compositor itself drop frames.
                if let Some(rest) = Duration::from_millis(16).checked_sub(started.elapsed()) {
                    std::thread::sleep(rest);
                }
            }
        });
        Self { want, latest, stop }
    }

    /// Point the grabber at a patch (or None to let it sleep).
    fn set_want(&self, at: Option<(i32, i32)>) {
        let mut w = self.want.0.lock().unwrap();
        if *w != at {
            let wake = w.is_none();
            *w = at;
            if wake {
                self.want.1.notify_one();
            }
        }
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        // Under the lock, so the thread can't miss it between its check and its wait.
        let _g = self.want.0.lock().unwrap();
        self.stop.store(true, Ordering::Relaxed);
        self.want.1.notify_one();
    }
}

/// A click-through, always-on-top layered window with its own surface.
struct Layer {
    hwnd: HWND,
    size: i32,
    out: Surface,
    shown: bool,
}

impl Layer {
    fn new(hinstance: HINSTANCE, base: i32, exclude_from_capture: bool) -> Result<Self> {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("WingsuitOverlay"),
                w!(""),
                WS_POPUP,
                0,
                0,
                base,
                base,
                None,
                None,
                Some(hinstance),
                None,
            )?;
            if exclude_from_capture {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let size = base * dpi / 96;
            Ok(Self { hwnd, size, out: Surface::new(size)?, shown: false })
        }
    }

    fn pixels(&self) -> &[u32] {
        let n = self.size as usize;
        unsafe { std::slice::from_raw_parts(self.out.pixels, n * n) }
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        let n = self.size as usize;
        unsafe { std::slice::from_raw_parts_mut(self.out.pixels, n * n) }
    }

    /// Put the window's centre pixel at `center` (whole pixels).
    fn present(&mut self, center: (i32, i32), alpha: f32) {
        let half = self.size / 2;
        let dst = POINT { x: center.0 - half, y: center.1 - half };
        let size = SIZE { cx: self.size, cy: self.size };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(self.hwnd, None, Some(&dst), Some(&size), Some(self.out.dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
            if !self.shown {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.shown = true;
            }
        }
    }

    fn hide(&mut self) {
        if self.shown {
            unsafe {
                let _ = ShowWindow(self.hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
            }
            self.shown = false;
        }
    }

    /// Raise above other topmost windows (the dot must stay above its ripples).
    fn raise(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos};
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// A ripple pinned where it started: its own window (always excluded from
/// screen capture, since it only shows refracted screen pixels), its own
/// background grabber, and its own clock.
struct RippleLayer {
    layer: Layer,
    grabber: Grabber,
    bg: Vec<u32>,
    bg_seq: u64,
    state: Ripple,
    center: (i32, i32),
    /// When this ripple was triggered (to recycle the oldest if all are busy).
    born: Instant,
}

impl RippleLayer {
    fn new(hinstance: HINSTANCE) -> Result<Self> {
        let layer = Layer::new(hinstance, BASE_SIZE, true)?;
        let size = layer.size;
        Ok(Self {
            grabber: Grabber::start(size),
            bg: vec![0; (size * size) as usize],
            bg_seq: 0,
            state: Ripple::Idle,
            center: (0, 0),
            born: Instant::now(),
            layer,
        })
    }

    fn start(&mut self, center: (i32, i32), now: Instant) {
        self.center = center;
        self.state = Ripple::Capturing(now);
        self.born = now;
        self.bg_seq = 0;
    }

    fn top_left(&self) -> (i32, i32) {
        let half = self.layer.size / 2;
        (self.center.0 - half, self.center.1 - half)
    }

    /// Keep the grabber pointed at our patch; take its newest capture of exactly
    /// this spot. Returns whether a background is available.
    fn update_background(&mut self) -> bool {
        let active = self.state != Ripple::Idle;
        let at = self.top_left();
        self.grabber.set_want(active.then_some(at));
        if !active {
            return false;
        }
        let g = self.grabber.latest.lock().unwrap();
        if g.2 == at && g.1 != self.bg_seq {
            self.bg.copy_from_slice(&g.0);
            self.bg_seq = g.1;
        }
        self.bg_seq != 0 && g.2 == at
    }

    /// Advance one frame. Returns the progress (0..1) if it drew something.
    fn frame(&mut self, now: Instant) -> Option<f32> {
        let have_bg = self.update_background();
        if let Ripple::Capturing(since) = self.state
            && (have_bg || now.duration_since(since) > Duration::from_millis(120))
        {
            self.state = Ripple::Running(now);
        }
        let Ripple::Running(since) = self.state else {
            if self.state == Ripple::Idle {
                self.layer.hide();
            }
            return None;
        };
        let p = now.duration_since(since).as_secs_f32() / RIPPLE;
        if p >= 1.0 || !have_bg {
            if p >= 1.0 {
                self.state = Ripple::Idle;
                self.grabber.set_want(None);
            }
            self.layer.hide();
            return None;
        }
        self.paint(p);
        self.layer.present(self.center, 1.0);
        Some(p)
    }

    /// Fragment-shader style refraction wave: a smooth bump travels outwards
    /// and bends the screen beneath it like light through water (each pixel
    /// samples the captured background displaced along the wave's slope), with
    /// soft light across its crest. No outlines; fades in, then out.
    fn paint(&mut self, p: f32) {
        let n = self.layer.size as usize;
        let s = n as f32;
        let scale = s / BASE_SIZE as f32;
        let c = s / 2.0;
        let r = 8.3 * scale; // the dot's radius: the wave is born just outside it
        let e = 1.0 - (1.0 - p).powi(3); // ease-out cubic
        let radius = r + (5.0 + e * 15.0) * scale; // travels ~15 px
        let width = (5.0 + 3.5 * p) * scale; // full-bodied, spreads as it travels
        let attack = (p / 0.15).min(1.0); // fade in over ~90 ms
        let attack = attack * attack * (3.0 - 2.0 * attack);
        let amp = attack * (1.0 - p).powf(1.4);

        let bg = &self.bg;
        let sample = |x: f32, y: f32| -> (f32, f32, f32) {
            let x = x.clamp(0.0, s - 1.001);
            let y = y.clamp(0.0, s - 1.001);
            let (x0, y0) = (x as usize, y as usize);
            let (tx, ty) = (x - x0 as f32, y - y0 as f32);
            let at = |xx: usize, yy: usize| {
                let p = bg[yy * n + xx];
                ((p & 0xFF) as f32, ((p >> 8) & 0xFF) as f32, ((p >> 16) & 0xFF) as f32)
            };
            let (a, b, c, d) = (at(x0, y0), at(x0 + 1, y0), at(x0, y0 + 1), at(x0 + 1, y0 + 1));
            let lerp = |p: f32, q: f32, t: f32| p + (q - p) * t;
            (
                lerp(lerp(a.0, b.0, tx), lerp(c.0, d.0, tx), ty),
                lerp(lerp(a.1, b.1, tx), lerp(c.1, d.1, tx), ty),
                lerp(lerp(a.2, b.2, tx), lerp(c.2, d.2, tx), ty),
            )
        };

        let out = self.layer.pixels_mut();
        for y in 0..n {
            for x in 0..n {
                let (dx, dy) = (x as f32 + 0.5 - c, y as f32 + 0.5 - c);
                let d = (dx * dx + dy * dy).sqrt().max(1e-4);
                let u = (d - radius) / width;
                // (outside ±2.6 widths the bump is < 0.1% — skip the work)
                if u.abs() >= 2.6 {
                    out[y * n + x] = 0;
                    continue;
                }
                let g = (-u * u).exp(); // bump profile
                let slope = -2.0 * u * g; // derivative: which side of the crest
                let mask = (g * 1.8).min(1.0) * amp.sqrt();
                if mask <= 0.004 {
                    out[y * n + x] = 0;
                    continue;
                }
                let disp = slope * amp * 4.5 * scale; // lens bend
                let (b, gg, rr) = sample(x as f32 - dx / d * disp, y as f32 - dy / d * disp);
                let sheen = (g * amp * 14.0 + slope.max(0.0) * amp * 20.0).min(36.0);
                let a8 = (mask * 255.0).round() as u32;
                let ch = |v: f32| ((v + sheen).min(255.0) * mask).round() as u32;
                out[y * n + x] = (a8 << 24) | (ch(rr) << 16) | (ch(gg) << 8) | ch(b);
            }
        }
    }

    /// Debug: write the frame composited over the captured background as a BMP.
    fn dump(&self, dir: &std::path::Path, layer: usize, no: u32) {
        let n = self.layer.size as usize;
        let out = self.layer.pixels();
        let mut px = Vec::with_capacity(n * n * 4);
        for y in (0..n).rev() {
            for x in 0..n {
                let (o, b) = (out[y * n + x], self.bg[y * n + x]);
                let a = (o >> 24) & 0xFF;
                for sh in [0, 8, 16] {
                    let c = ((o >> sh) & 0xFF) + (((b >> sh) & 0xFF) * (255 - a)) / 255;
                    px.push(c.min(255) as u8);
                }
                px.push(255);
            }
        }
        let size = 54 + px.len() as u32;
        let mut f = Vec::with_capacity(size as usize);
        f.extend_from_slice(b"BM");
        f.extend_from_slice(&size.to_le_bytes());
        f.extend_from_slice(&[0, 0, 0, 0]);
        f.extend_from_slice(&54u32.to_le_bytes());
        f.extend_from_slice(&40u32.to_le_bytes());
        f.extend_from_slice(&(n as i32).to_le_bytes());
        f.extend_from_slice(&(n as i32).to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&32u16.to_le_bytes());
        f.extend_from_slice(&[0u8; 24]);
        f.extend_from_slice(&px);
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join(format!("ripple_{layer}_{no:05}.bmp")), f);
    }
}

struct Painter {
    dot: Layer,
    /// What's under the dot, for its difference blend.
    dot_grab: Grabber,
    /// The latest capture under the dot, and where it was taken.
    dot_bg: Vec<u32>,
    dot_bg_at: (i32, i32),
    dot_bg_seq: u64,
    ripples: Vec<RippleLayer>,
    /// Debug: dump ripple frames as BMPs into this directory (WINGSUIT_OVERLAY_DUMP).
    dump: Option<std::path::PathBuf>,
}

impl Painter {
    fn new() -> Result<Self> {
        unsafe {
            // Physical-pixel coordinates, matching UI Automation's rectangles.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                lpszClassName: w!("WingsuitOverlay"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let mut ripples = Vec::new();
            for _ in 0..RIPPLE_POOL {
                ripples.push(RippleLayer::new(hinstance)?);
            }
            // Created last so it starts above the ripple windows. Always out of
            // screen capture: it reads the screen under itself (difference
            // blend), and the vision brain's screenshots shouldn't show it.
            let dot = Layer::new(hinstance, DOT_BASE, true)?;
            let dot_grab = Grabber::start(dot.size);
            let n = (dot.size * dot.size) as usize;
            let dump = std::env::var_os("WINGSUIT_OVERLAY_DUMP").map(std::path::PathBuf::from);
            Ok(Self { dot, dot_grab, dot_bg: vec![0; n], dot_bg_at: (i32::MIN, i32::MIN), dot_bg_seq: 0, ripples, dump })
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        let mut pos = (0.0f32, 0.0f32);
        let mut vel = (0.0f32, 0.0f32);
        let mut target = pos;
        let mut alpha = 0.0f32;
        let mut want_visible = false;
        let mut last_look = Instant::now();
        // The dot is heading to a new target and should ripple when it lands.
        let mut ripple_pending = false;
        let mut last_ripple: Option<Instant> = None;
        let mut last_cursor = cursor_pos();
        let start = Instant::now();
        let mut prev = Instant::now();
        let mut quitting = false;
        let mut last_raise = Instant::now() - Duration::from_secs(1);
        let mut frame_no = 0u32;
        let mut pending: Vec<Cmd> = Vec::new();
        // WINGSUIT_OVERLAY_STATS=1 prints frame pacing and paint cost on exit.
        let stats = std::env::var_os("WINGSUIT_OVERLAY_STATS").is_some();
        let (mut frames, mut paint_total, mut max_gap, mut first_frame) = (0u32, Duration::ZERO, Duration::ZERO, None::<Instant>);
        let (mut ripple_frames, mut ripple_time) = (0u32, 0.0f32);

        loop {
            // Fully hidden and nothing playing: sleep until a command arrives
            // instead of spinning at the refresh rate.
            let any_ripple = self.ripples.iter().any(|r| r.state != Ripple::Idle);
            if alpha <= 0.0 && !want_visible && !any_ripple && !quitting && !self.dot.shown {
                // Never sleep with the user's pointer hidden (a Look cancelled
                // before the dot ever showed).
                if CURSOR_HIDDEN.load(Ordering::SeqCst) {
                    restore_system_cursor();
                }
                let first = loop {
                    match rx.recv_timeout(IDLE_PUMP) {
                        Ok(cmd) => break Some(cmd),
                        Err(RecvTimeoutError::Timeout) => pump_messages(),
                        Err(RecvTimeoutError::Disconnected) => break None,
                    }
                };
                // Resume as if the last frame were just now: no stale cursor
                // (would read as the user grabbing the mouse) or time jump.
                last_cursor = cursor_pos();
                prev = Instant::now();
                match first {
                    Some(cmd) => pending.push(cmd),
                    None => quitting = true,
                }
            }
            pending.extend(rx.try_iter());
            for cmd in pending.drain(..) {
                match cmd {
                    Cmd::Look(x, y) => {
                        if alpha < 0.05 {
                            // Appear where the user's cursor is, then glide away from it.
                            let (cx, cy) = cursor_pos();
                            pos = (cx as f32, cy as f32);
                            vel = (0.0, 0.0);
                        }
                        let new = (x as f32, y as f32);
                        // Same spot again (e.g. looked at while thinking, then acted on):
                        // don't ripple twice.
                        let same = (new.0 - target.0).abs() < 3.0 && (new.1 - target.1).abs() < 3.0;
                        if !same || alpha < 0.05 {
                            ripple_pending = true;
                        }
                        target = new;
                        want_visible = true;
                        last_look = Instant::now();
                        hide_system_cursor();
                    }
                    Cmd::Idle => want_visible = false,
                    Cmd::Quit => {
                        want_visible = false;
                        quitting = true;
                    }
                }
            }
            let any_ripple = self.ripples.iter().any(|r| r.state != Ripple::Idle);
            if quitting && alpha <= 0.0 && !any_ripple {
                break;
            }

            // The user moved the mouse (not to where we are clicking): hand back control.
            let cur = cursor_pos();
            let moved = (cur.0 - last_cursor.0).abs() + (cur.1 - last_cursor.1).abs() > 3;
            let ours = crate::stop::agent_moving() || ((cur.0 as f32 - target.0).abs() < 4.0 && (cur.1 as f32 - target.1).abs() < 4.0);
            if moved && !ours && want_visible {
                // The user grabbed the mouse: give it back and stop the agent
                // (not while a question waits: they may look around to answer).
                want_visible = false;
                restore_system_cursor();
                if !crate::stop::answering() {
                    crate::stop::request();
                }
            }
            last_cursor = cur;
            if want_visible && last_look.elapsed() > IDLE_AFTER {
                want_visible = false;
            }

            let now = Instant::now();
            let dt = now.duration_since(prev).as_secs_f32().min(0.05);
            prev = now;
            // Critically damped spring: eases in and out, never overshoots.
            // Integrated in small sub-steps so it stays stable at any frame rate.
            let steps = ((dt / 0.004).ceil() as usize).max(1);
            let h = dt / steps as f32;
            for _ in 0..steps {
                let ax = OMEGA * OMEGA * (target.0 - pos.0) - 2.0 * OMEGA * vel.0;
                let ay = OMEGA * OMEGA * (target.1 - pos.1) - 2.0 * OMEGA * vel.1;
                vel.0 += ax * h;
                vel.1 += ay * h;
                pos.0 += vel.0 * h;
                pos.1 += vel.1 * h;
            }
            let fade_speed = if want_visible { 6.0 } else { 3.0 };
            alpha = (alpha + if want_visible { dt * fade_speed } else { -dt * fade_speed }).clamp(0.0, 1.0);

            // Launch a ripple as the dot lands (not after its glide has died out).
            if ripple_pending && alpha > 0.0 {
                let dist = (target.0 - pos.0).abs() + (target.1 - pos.1).abs();
                let speed = vel.0.abs() + vel.1.abs();
                if dist < 6.0 && speed < 400.0 {
                    ripple_pending = false;
                    let center = (target.0.floor() as i32, target.1.floor() as i32);
                    // A free layer, else recycle the oldest.
                    let idx = self
                        .ripples
                        .iter()
                        .position(|r| r.state == Ripple::Idle)
                        .unwrap_or_else(|| (0..self.ripples.len()).min_by_key(|&i| self.ripples[i].born).unwrap_or(0));
                    self.ripples[idx].start(center, now);
                    last_ripple = Some(now);
                    self.dot.raise();
                }
            }

            // Ripples: each keeps playing where it started, independent of the dot.
            let tp = Instant::now();
            let mut rippling = false;
            for (i, r) in self.ripples.iter_mut().enumerate() {
                if r.frame(now).is_some() {
                    rippling = true;
                    if let Some(dir) = &self.dump {
                        r.dump(dir, i, frame_no);
                    }
                }
            }
            // The dot.
            if alpha <= 0.0 {
                self.dot_grab.set_want(None);
                if self.dot.shown {
                    self.dot.hide();
                    restore_system_cursor();
                }
            } else {
                let t = start.elapsed().as_secs_f32();
                // Smooth swell of brightness when a ripple starts (rises and falls).
                let since = last_ripple.map(|s| now.duration_since(s).as_secs_f32() / RIPPLE).unwrap_or(1.0);
                let flash = if (0.0..0.4).contains(&since) { (since / 0.4 * std::f32::consts::PI).sin() * 0.25 } else { 0.0 };
                let center = (pos.0.floor(), pos.1.floor());
                // Capture under where the dot is now; paint with the newest capture.
                let half = self.dot.size / 2;
                let top_left = (center.0 as i32 - half, center.1 as i32 - half);
                self.dot_grab.set_want(Some(top_left));
                {
                    let g = self.dot_grab.latest.lock().unwrap();
                    if g.1 != self.dot_bg_seq {
                        self.dot_bg.copy_from_slice(&g.0);
                        self.dot_bg_seq = g.1;
                        self.dot_bg_at = g.2;
                    }
                }
                // Sub-pixel glide: the window moves in whole pixels, the fraction is drawn.
                self.paint_dot(t, flash, (pos.0 - center.0, pos.1 - center.1), top_left);
                self.dot.present((center.0 as i32, center.1 as i32), alpha);
                // Stay above the taskbar and other topmost windows.
                if last_raise.elapsed() > Duration::from_millis(250) {
                    for r in &self.ripples {
                        if r.layer.shown {
                            r.layer.raise();
                        }
                    }
                    self.dot.raise();
                    last_raise = Instant::now();
                }
            }
            frame_no += 1;
            if stats && (alpha > 0.0 || rippling) {
                paint_total += tp.elapsed();
                frames += 1;
                first_frame.get_or_insert(tp);
                max_gap = max_gap.max(Duration::from_secs_f32(dt));
                if rippling {
                    ripple_frames += 1;
                    ripple_time += dt;
                }
            }

            pump_messages();
            // Wait for the next compositor frame: smooth at the monitor's refresh
            // rate (Windows' default sleep granularity is ~15.6 ms, which stutters).
            if unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }.is_err() {
                std::thread::sleep(FRAME);
            }
        }
        if stats && frames > 0 {
            let span = first_frame.map(|f| f.elapsed().as_secs_f32()).unwrap_or(1.0);
            let idle_frames = frames.saturating_sub(ripple_frames);
            eprintln!(
                "overlay: {frames} frames, {:.0} fps (during ripples {:.0}, otherwise {:.0}), paint {:.0} us/frame avg, worst frame gap {:.1} ms",
                frames as f32 / span,
                ripple_frames as f32 / ripple_time.max(1e-3),
                idle_frames as f32 / (span - ripple_time).max(1e-3),
                paint_total.as_secs_f64() * 1e6 / frames as f64,
                max_gap.as_secs_f64() * 1e3
            );
        }
        restore_system_cursor();
    }

    /// The dot: a borderless disc with a crisp, ~1 px anti-aliased edge that
    /// breathes slightly, in "difference" colour: white minus what's under
    /// each pixel, so it reads on dark and light things alike (and inverts
    /// colours). `offset` is the sub-pixel position in its window; `top_left`
    /// where the window is on screen.
    fn paint_dot(&mut self, t: f32, flash: f32, offset: (f32, f32), top_left: (i32, i32)) {
        let n = self.dot.size as usize;
        let s = n as f32;
        let scale = s / DOT_BASE as f32;
        let (cx, cy) = (s / 2.0 + offset.0, s / 2.0 + offset.1);
        let breathe = (t * 3.0).sin() * 0.5 + 0.5;
        let r = (8.0 + breathe * 0.6) * scale;
        let aa = 0.75 * scale;
        let alpha = (0.92 + flash).min(1.0);
        // The capture may be a frame behind the window: shift into it.
        let have_bg = self.dot_bg_seq > 0;
        let (sx, sy) = (top_left.0 - self.dot_bg_at.0, top_left.1 - self.dot_bg_at.1);
        let bg = std::mem::take(&mut self.dot_bg);
        let out = self.dot.pixels_mut();
        for y in 0..n {
            for x in 0..n {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                let a = ((r - d) / (2.0 * aa) + 0.5).clamp(0.0, 1.0) * alpha;
                if a <= 0.0 {
                    out[y * n + x] = 0;
                    continue;
                }
                let (bx, by) = (x as i32 + sx, y as i32 + sy);
                let under = if have_bg && bx >= 0 && by >= 0 && (bx as usize) < n && (by as usize) < n { bg[by as usize * n + bx as usize] } else { 0 };
                let (r8, g8, b8) = (255 - ((under >> 16) & 0xFF), 255 - ((under >> 8) & 0xFF), 255 - (under & 0xFF));
                let a8 = (a * 255.0).round() as u32;
                let p = |c: u32| (c * a8 + 127) / 255;
                out[y * n + x] = (a8 << 24) | (p(r8) << 16) | (p(g8) << 8) | p(b8);
            }
        }
        self.dot_bg = bg;
    }
}

fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}
