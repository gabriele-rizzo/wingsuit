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
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{self, Receiver, Sender};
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
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetSystemCursor, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, ShowWindow, SystemParametersInfoW, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

/// Base size of the overlay window at 96 DPI (room for the ripple).
const BASE_SIZE: i32 = 104;
/// Ripple length.
const RIPPLE: f32 = 0.6;
/// Fade out after this long without a new target.
const IDLE_AFTER: Duration = Duration::from_millis(1600);
/// Fallback frame time when compositor sync isn't available.
const FRAME: Duration = Duration::from_millis(8);
/// Spring stiffness (rad/s) of the glide; critically damped, settles in ~250 ms.
const OMEGA: f32 = 18.0;

static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Arrival ripple lifecycle. The clock only starts once the dot has settled
/// and the background under it has been captured, so the wave never pops in
/// late or restarts mid-way.
#[derive(Clone, Copy, PartialEq)]
enum Ripple {
    Idle,
    /// Waiting for the dot to settle on its target.
    Pending,
    /// Settled; waiting for the screen patch under it (since `Instant`).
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

/// Latest patch, capture counter, and where it was captured.
type Patch = (Vec<u32>, u64, (i32, i32));

/// Grabs the screen under the overlay on its own thread while a ripple runs.
/// A screen BitBlt costs ~7 ms (GPU readback), so doing it in the render loop
/// would drop frames; the render loop just uses the latest patch.
struct Grabber {
    /// Top-left of the patch to capture, or None when idle.
    want: Arc<Mutex<Option<(i32, i32)>>>,
    /// Latest captured patch (BGRA, top-down), a counter bumped per capture,
    /// and the top-left it was captured at.
    latest: Arc<Mutex<Patch>>,
    stop: Arc<AtomicBool>,
}

impl Grabber {
    fn start(size: i32) -> Self {
        let want = Arc::new(Mutex::new(None::<(i32, i32)>));
        let latest: Arc<Mutex<Patch>> = Arc::new(Mutex::new((vec![0u32; (size * size) as usize], 0, (i32::MIN, i32::MIN))));
        let stop = Arc::new(AtomicBool::new(false));
        let (w, l, s) = (want.clone(), latest.clone(), stop.clone());
        let _ = std::thread::Builder::new().name("wingsuit-overlay-grab".into()).spawn(move || {
            unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let Ok(surface) = Surface::new(size) else { return };
            let n = (size * size) as usize;
            while !s.load(Ordering::Relaxed) {
                let at = *w.lock().unwrap();
                let Some((x, y)) = at else {
                    std::thread::sleep(Duration::from_millis(4));
                    continue;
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
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Painter {
    hwnd: HWND,
    size: i32,
    /// What we draw and hand to UpdateLayeredWindow.
    out: Surface,
    /// The screen under the cursor (latest patch from the grabber).
    bg: Vec<u32>,
    bg_seq: u64,
    grabber: Grabber,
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
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("WingsuitOverlay"),
                w!(""),
                WS_POPUP,
                0,
                0,
                BASE_SIZE,
                BASE_SIZE,
                None,
                None,
                Some(hinstance),
                None,
            )?;
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let size = BASE_SIZE * dpi / 96;

            let dump = std::env::var_os("WINGSUIT_OVERLAY_DUMP").map(std::path::PathBuf::from);
            Ok(Self {
                hwnd,
                size,
                out: Surface::new(size)?,
                bg: vec![0; (size * size) as usize],
                bg_seq: 0,
                grabber: Grabber::start(size),
                dump,
            })
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        let mut pos = (0.0f32, 0.0f32);
        let mut vel = (0.0f32, 0.0f32);
        let mut target = pos;
        let mut alpha = 0.0f32;
        let mut want_visible = false;
        let mut last_look = Instant::now();
        let mut ripple_state = Ripple::Idle;
        let mut shown = false;
        let mut last_cursor = cursor_pos();
        let start = Instant::now();
        let mut prev = Instant::now();
        let mut quitting = false;
        let mut excluded = false;
        let mut frame_no = 0u32;
        // WINGSUIT_OVERLAY_STATS=1 prints frame pacing and paint cost on exit.
        let stats = std::env::var_os("WINGSUIT_OVERLAY_STATS").is_some();
        let (mut frames, mut paint_total, mut max_gap, mut first_frame) = (0u32, Duration::ZERO, Duration::ZERO, None::<Instant>);
        let (mut captures, mut capture_total) = (0u32, Duration::ZERO);
        let (mut ripple_frames, mut ripple_time) = (0u32, 0.0f32);

        loop {
            for cmd in rx.try_iter() {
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
                        // don't restart the ripple.
                        let same = (new.0 - target.0).abs() < 3.0 && (new.1 - target.1).abs() < 3.0;
                        if !same || ripple_state == Ripple::Idle && alpha < 0.05 {
                            ripple_state = Ripple::Pending;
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
            if rx.try_recv().is_err() && quitting && alpha <= 0.0 {
                break;
            }

            // The user moved the mouse (not to where we are clicking): hand back control.
            let cur = cursor_pos();
            let moved = (cur.0 - last_cursor.0).abs() + (cur.1 - last_cursor.1).abs() > 3;
            let ours = (cur.0 as f32 - target.0).abs() < 4.0 && (cur.1 as f32 - target.1).abs() < 4.0;
            if moved && !ours && want_visible {
                want_visible = false;
                restore_system_cursor();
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

            if alpha <= 0.0 {
                if shown {
                    unsafe {
                        let _ = ShowWindow(self.hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
                    }
                    shown = false;
                    restore_system_cursor();
                }
            } else {
                let t = start.elapsed().as_secs_f32();
                // Ripple lifecycle: settle -> capture -> run.
                let half = self.size / 2;
                let at = (target.0.floor() as i32 - half, target.1.floor() as i32 - half);
                if ripple_state == Ripple::Pending {
                    let dist = (target.0 - pos.0).abs() + (target.1 - pos.1).abs();
                    let speed = vel.0.abs() + vel.1.abs();
                    // Start as the dot lands, not after its glide has fully died out.
                    if dist < 6.0 && speed < 400.0 {
                        ripple_state = Ripple::Capturing(now);
                    }
                }
                let capturing = matches!(ripple_state, Ripple::Capturing(_) | Ripple::Running(_));
                if capturing != excluded {
                    excluded = capturing;
                    unsafe {
                        let _ = SetWindowDisplayAffinity(self.hwnd, if capturing { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
                    }
                }
                let tc = Instant::now();
                let have_bg = self.update_background(capturing, at);
                if let Ripple::Capturing(since) = ripple_state
                    && (have_bg || now.duration_since(since) > Duration::from_millis(120))
                {
                    ripple_state = Ripple::Running(now);
                }
                let ripple = match ripple_state {
                    Ripple::Running(since) => {
                        let p = now.duration_since(since).as_secs_f32() / RIPPLE;
                        if p >= 1.0 {
                            ripple_state = Ripple::Idle;
                            -1.0
                        } else {
                            p
                        }
                    }
                    _ => -1.0,
                };
                // The window sits on whole pixels. Normally it follows the dot and the
                // fraction shifts the drawing (sub-pixel glide). While rippling it is
                // pinned to the target so the captured patch lines up, and the dot
                // keeps gliding inside it — no snapping.
                let anchor = if capturing { (target.0.floor(), target.1.floor()) } else { (pos.0.floor(), pos.1.floor()) };
                let dot = (pos.0 - anchor.0, pos.1 - anchor.1);
                let wave_at = (target.0 - anchor.0, target.1 - anchor.1);
                let rippling = ripple >= 0.0;
                let have_bg = have_bg && rippling;
                if stats && have_bg {
                    captures += 1;
                    capture_total += tc.elapsed();
                }
                if stats && rippling {
                    ripple_frames += 1;
                    ripple_time += dt;
                }
                let tp = Instant::now();
                self.paint(t, ripple, dot, wave_at, have_bg);
                if have_bg && let Some(dir) = &self.dump {
                    self.dump_frame(dir, frame_no);
                }
                frame_no += 1;
                if stats {
                    paint_total += tp.elapsed();
                    frames += 1;
                    first_frame.get_or_insert(tp);
                    max_gap = max_gap.max(Duration::from_secs_f32(dt));
                }
                self.present(anchor, alpha);
                if !shown {
                    unsafe {
                        let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    }
                    shown = true;
                }
            }

            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            // Wait for the next compositor frame: smooth at the monitor's refresh
            // rate (Windows' default sleep granularity is ~15.6 ms, which stutters).
            if unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }.is_err() {
                std::thread::sleep(FRAME);
            }
        }
        if stats && frames > 0 {
            let span = first_frame.map(|f| f.elapsed().as_secs_f32()).unwrap_or(1.0);
            eprintln!(
                "overlay: {frames} frames, {:.0} fps, paint {:.0} us/frame avg, worst frame gap {:.1} ms, screen capture {:.0} us avg over {captures} ripple frames",
                frames as f32 / span,
                paint_total.as_secs_f64() * 1e6 / frames as f64,
                max_gap.as_secs_f64() * 1e3,
                if captures > 0 { capture_total.as_secs_f64() * 1e6 / captures as f64 } else { 0.0 }
            );
            let idle_frames = frames.saturating_sub(ripple_frames);
            eprintln!(
                "overlay: during ripples {:.0} fps, otherwise {:.0} fps",
                ripple_frames as f32 / ripple_time.max(1e-3),
                idle_frames as f32 / (span - ripple_time).max(1e-3)
            );
        }
        restore_system_cursor();
    }

    /// Point the grabber at the patch under the overlay (or idle it) and take
    /// its newest capture. Returns whether a background is available.
    /// Point the grabber at `at` (top-left of the patch) or idle it, and take
    /// its newest capture of exactly that spot. Returns whether one is available.
    fn update_background(&mut self, active: bool, at: (i32, i32)) -> bool {
        *self.grabber.want.lock().unwrap() = active.then_some(at);
        if !active {
            self.bg_seq = 0;
            return false;
        }
        let g = self.grabber.latest.lock().unwrap();
        if g.2 == at && g.1 != self.bg_seq {
            self.bg.copy_from_slice(&g.0);
            self.bg_seq = g.1;
        }
        self.bg_seq != 0 && g.2 == at
    }

    /// Draw the cursor into `out` as premultiplied BGRA, fragment-shader style.
    ///
    /// - A borderless white dot with a crisp, ~1 px anti-aliased edge.
    /// - On arrival, a refraction wave: a smooth bump travels outwards and bends
    ///   the screen beneath it like light through water (each pixel samples the
    ///   captured background displaced along the wave's slope), with a faint
    ///   soft light across its crest. No outlines.
    ///
    /// `dot` and `wave_at` are offsets (px) from the window's centre pixel.
    fn paint(&self, t: f32, ripple: f32, dot: (f32, f32), wave_at: (f32, f32), have_bg: bool) {
        let n = self.size as usize;
        let s = self.size as f32;
        let scale = s / BASE_SIZE as f32;
        let (cx, cy) = (s / 2.0 + dot.0, s / 2.0 + dot.1);
        let (wx, wy) = (s / 2.0 + wave_at.0, s / 2.0 + wave_at.1);
        let breathe = (t * 3.0).sin() * 0.5 + 0.5;
        let r = (8.0 + breathe * 0.6) * scale;
        let aa = 0.75 * scale;

        // Wave state for this frame.
        let wave = (ripple >= 0.0 && have_bg).then(|| {
            let p = ripple;
            let e = 1.0 - (1.0 - p).powi(3); // ease-out cubic
            // Born just outside the dot so it's visible from the first frame.
            let radius = r + (5.0 + e * 15.0) * scale; // travels ~15 px
            let width = (5.0 + 3.5 * p) * scale; // full-bodied, spreads as it travels
            let attack = (p / 0.15).min(1.0); // fade in over ~90 ms
            let attack = attack * attack * (3.0 - 2.0 * attack);
            let amp = attack * (1.0 - p).powf(1.4);
            (radius, width, amp)
        });
        // Smooth swell of the dot's brightness (rises and falls, no pop).
        let flash = if (0.0..0.4).contains(&ripple) { (ripple / 0.4 * std::f32::consts::PI).sin() * 0.25 } else { 0.0 };
        let dot_alpha = 0.6 + flash;

        let out = unsafe { std::slice::from_raw_parts_mut(self.out.pixels, n * n) };
        let bg = &self.bg;
        // Bilinear sample of the background, returns (b, g, r) in 0..255.
        let sample = |x: f32, y: f32| -> (f32, f32, f32) {
            let x = x.clamp(0.0, s - 1.001);
            let y = y.clamp(0.0, s - 1.001);
            let (x0, y0) = (x as usize, y as usize);
            let (tx, ty) = (x - x0 as f32, y - y0 as f32);
            let at = |xx: usize, yy: usize| {
                let p = bg[yy * n + xx];
                (((p) & 0xFF) as f32, ((p >> 8) & 0xFF) as f32, ((p >> 16) & 0xFF) as f32)
            };
            let (a, b, c, d) = (at(x0, y0), at(x0 + 1, y0), at(x0, y0 + 1), at(x0 + 1, y0 + 1));
            let lerp = |p: f32, q: f32, t: f32| p + (q - p) * t;
            (
                lerp(lerp(a.0, b.0, tx), lerp(c.0, d.0, tx), ty),
                lerp(lerp(a.1, b.1, tx), lerp(c.1, d.1, tx), ty),
                lerp(lerp(a.2, b.2, tx), lerp(c.2, d.2, tx), ty),
            )
        };

        for y in 0..n {
            for x in 0..n {
                let (px_x, px_y) = (x as f32 + 0.5, y as f32 + 0.5);
                let (dx, dy) = (px_x - wx, px_y - wy);
                let d = (dx * dx + dy * dy).sqrt().max(1e-4);
                let dd = ((px_x - cx).powi(2) + (px_y - cy).powi(2)).sqrt();

                // Refraction layer (premultiplied colour + alpha).
                let (mut lb, mut lg, mut lr, mut la) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                if let Some((radius, width, amp)) = wave
                    && ((d - radius) / width).abs() < 2.6
                {
                    // (outside ±2.6 widths the bump is < 0.1% — skip the work)
                    let u = (d - radius) / width;
                    let g = (-u * u).exp(); // bump profile
                    let slope = -2.0 * u * g; // its derivative, sign = which side of the crest
                    let mask = (g * 1.8).min(1.0) * amp.min(1.0).sqrt();
                    if mask > 0.004 {
                        // bend: a lens bulge travelling outwards
                        let disp = slope * amp * 4.5 * scale;
                        let (sx, sy) = (x as f32 + 0.5 - dx / d * disp - 0.5, y as f32 + 0.5 - dy / d * disp - 0.5);
                        let (b, gg, rr) = sample(sx, sy);
                        // soft light across the crest, a little more on the leading edge
                        let sheen = (g * amp * 14.0 + slope.max(0.0) * amp * 20.0).min(36.0);
                        lb = (b + sheen).min(255.0) * mask;
                        lg = (gg + sheen).min(255.0) * mask;
                        lr = (rr + sheen).min(255.0) * mask;
                        la = mask;
                    }
                }

                // Dot on top: crisp disc, premultiplied white.
                let da = ((r - dd) / (2.0 * aa) + 0.5).clamp(0.0, 1.0) * dot_alpha.min(1.0);
                let a = da + la * (1.0 - da);
                let w = 255.0 * da;
                let b = w + lb * (1.0 - da);
                let g = w + lg * (1.0 - da);
                let rr = w + lr * (1.0 - da);
                out[y * n + x] = ((a * 255.0).round() as u32) << 24
                    | (rr.round() as u32) << 16
                    | (g.round() as u32) << 8
                    | b.round() as u32;
            }
        }
    }

    /// Debug: write the frame composited over the captured background as a BMP.
    fn dump_frame(&self, dir: &std::path::Path, no: u32) {
        let n = self.size as usize;

        let out = unsafe { std::slice::from_raw_parts(self.out.pixels, n * n) };
        let bg = &self.bg;
        let mut px = Vec::with_capacity(n * n * 4);
        for y in (0..n).rev() {
            for x in 0..n {
                let (o, b) = (out[y * n + x], bg[y * n + x]);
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
        let _ = std::fs::write(dir.join(format!("ripple_{no:05}.bmp")), f);
    }

    fn present(&self, pos: (f32, f32), alpha: f32) {
        // `pos` is whole pixels; the sub-pixel part was drawn into the bitmap.
        let half = self.size / 2;
        let dst = POINT { x: pos.0 as i32 - half, y: pos.1 as i32 - half };
        let size = SIZE { cx: self.size, cy: self.size };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (alpha * 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&dst),
                Some(&size),
                Some(self.out.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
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
