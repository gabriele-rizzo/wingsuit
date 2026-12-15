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
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCursor, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, MSG, OCR_APPSTARTING,
    OCR_CROSS, OCR_HAND, OCR_IBEAM, OCR_NO, OCR_NORMAL, OCR_SIZEALL, OCR_SIZENESW, OCR_SIZENS, OCR_SIZENWSE, OCR_SIZEWE,
    OCR_UP, OCR_WAIT, PM_REMOVE, PeekMessageW, RegisterClassW, SPI_SETCURSORS, SW_SHOWNOACTIVATE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetSystemCursor, ShowWindow, SystemParametersInfoW, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

/// Base size of the overlay window at 96 DPI (room for the ripple).
const BASE_SIZE: i32 = 84;
/// Ripple length.
const RIPPLE: f32 = 0.6;
/// Fade out after this long without a new target.
const IDLE_AFTER: Duration = Duration::from_millis(1600);
/// Fallback frame time when compositor sync isn't available.
const FRAME: Duration = Duration::from_millis(8);
/// Spring stiffness (rad/s) of the glide; critically damped, settles in ~250 ms.
const OMEGA: f32 = 18.0;

static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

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

struct Painter {
    hwnd: HWND,
    size: i32,
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    bitmap: HGDIOBJ,
    old: HGDIOBJ,
    pixels: *mut u32,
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

            let screen = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen));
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
            let dib = CreateDIBSection(Some(mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let bitmap: HGDIOBJ = dib.into();
            let old = SelectObject(mem_dc, bitmap);
            Ok(Self { hwnd, size, mem_dc, bitmap, old, pixels: bits.cast() })
        }
    }

    fn run(self, rx: Receiver<Cmd>) {
        let mut pos = (0.0f32, 0.0f32);
        let mut vel = (0.0f32, 0.0f32);
        let mut target = pos;
        let mut alpha = 0.0f32;
        let mut want_visible = false;
        let mut last_look = Instant::now();
        let mut arrived_at = Instant::now();
        let mut shown = false;
        let mut last_cursor = cursor_pos();
        let start = Instant::now();
        let mut prev = Instant::now();
        let mut quitting = false;
        // WINGSUIT_OVERLAY_STATS=1 prints frame pacing and paint cost on exit.
        let stats = std::env::var_os("WINGSUIT_OVERLAY_STATS").is_some();
        let (mut frames, mut paint_total, mut max_gap, mut first_frame) = (0u32, Duration::ZERO, Duration::ZERO, None::<Instant>);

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
                        target = (x as f32, y as f32);
                        want_visible = true;
                        last_look = Instant::now();
                        arrived_at = Instant::now() + Duration::from_millis(180);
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
                // A ripple right after arriving, then a gentle breathing ring.
                let since_arrival = now.saturating_duration_since(arrived_at).as_secs_f32();
                let ripple = if now >= arrived_at && since_arrival < RIPPLE { since_arrival / RIPPLE } else { -1.0 };
                // Whole pixels move the window; the fraction shifts the drawing,
                // so slow movement glides instead of stepping pixel by pixel.
                let fx = pos.0 - pos.0.floor();
                let fy = pos.1 - pos.1.floor();
                let tp = Instant::now();
                self.paint(t, ripple, fx, fy);
                if stats {
                    paint_total += tp.elapsed();
                    frames += 1;
                    first_frame.get_or_insert(tp);
                    max_gap = max_gap.max(Duration::from_secs_f32(dt));
                }
                self.present((pos.0.floor(), pos.1.floor()), alpha);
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
                "overlay: {frames} frames, {:.0} fps, paint {:.0} µs/frame avg, worst frame gap {:.1} ms",
                frames as f32 / span,
                paint_total.as_secs_f64() * 1e6 / frames as f64,
                max_gap.as_secs_f64() * 1e3
            );
        }
        restore_system_cursor();
    }

    /// Draw the cursor into the DIB as premultiplied BGRA, fragment-shader
    /// style (one function of distance per pixel):
    /// - a borderless white dot with a crisp, ~1 px anti-aliased edge;
    /// - on arrival: the dot flashes, then a sharp ring expands with an
    ///   ease-out curve, thinning and fading, followed by a fainter echo ring.
    fn paint(&self, t: f32, ripple: f32, fx: f32, fy: f32) {
        let s = self.size as f32;
        let scale = s / BASE_SIZE as f32;
        let (cx, cy) = (s / 2.0 + fx, s / 2.0 + fy);
        let breathe = (t * 3.0).sin() * 0.5 + 0.5;
        let r = (8.0 + breathe * 0.6) * scale;
        let aa = 0.75 * scale; // half-width of the anti-aliased edge, in px

        // Ripple parameters for this frame.
        let ring = |p: f32, strength: f32| -> Option<(f32, f32, f32)> {
            if !(0.0..1.0).contains(&p) {
                return None;
            }
            let e = 1.0 - (1.0 - p).powi(3); // ease-out cubic
            let radius = r + e * 24.0 * scale;
            let width = (1.6 - 0.9 * p) * scale; // thins as it grows
            let alpha = (1.0 - p).powi(2) * strength;
            Some((radius, width, alpha))
        };
        let (main, echo, flash) = if ripple >= 0.0 {
            (ring(ripple, 0.75), ring((ripple - 0.18) / 0.82, 0.35), (1.0 - ripple / 0.35).max(0.0) * 0.35)
        } else {
            (None, None, 0.0)
        };
        let dot_alpha = 0.6 + flash;

        let px = unsafe { std::slice::from_raw_parts_mut(self.pixels, (self.size * self.size) as usize) };
        for y in 0..self.size {
            for x in 0..self.size {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let d = (dx * dx + dy * dy).sqrt();
                // crisp disc: coverage falls from 1 to 0 across ~1.5 px at the edge
                let mut a = ((r - d) / (2.0 * aa) + 0.5).clamp(0.0, 1.0) * dot_alpha;
                for (radius, width, alpha) in [main, echo].into_iter().flatten() {
                    // crisp ring: anti-aliased band of the given width
                    let band = ((width * 0.5 - (d - radius).abs()) / (2.0 * aa) + 0.5).clamp(0.0, 1.0);
                    a = a.max(band * alpha);
                }
                let a8 = (a.min(1.0) * 255.0).round() as u32;
                px[(y * self.size + x) as usize] = (a8 << 24) | (a8 << 16) | (a8 << 8) | a8;
            }
        }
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
                Some(self.mem_dc),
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
            SelectObject(self.mem_dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem_dc);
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
