//! The agent's cursor, the same as on Windows (`wingsuit-windows/src/overlay.rs`;
//! keep them in step): a borderless white disc that appears at your mouse,
//! glides to whatever the agent is looking at, and sends out a lens ripple
//! (the screen beneath bends like water, no outline) as it lands. It fades
//! after 1.6 s idle. While it shows, your own pointer is hidden so there is
//! only ever one pointer on screen; moving the mouse yourself brings yours
//! back and stops the agent. The hide belongs to the host process, so macOS
//! restores the pointer by itself if the host ever dies.
//!
//! The cursor, the glow ([`crate::glow`]) and the caption ([`crate::caption`]) are drawn by a small helper
//! process: AppKit windows need the main thread, which the CLI's runtime and
//! the desktop app already use. The helper is the same executable started
//! with [`HOST_ARG`]; it reads commands from stdin and exits when the pipe
//! closes, so it never outlives the process that started it. Binaries that
//! show the overlay call [`run_host_if_requested`] first thing in `main`.

use std::io::Write;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};

/// The argument that turns the executable into the overlay host.
pub const HOST_ARG: &str = "__wingsuit-overlay-host";

struct Host {
    child: Child,
    stdin: ChildStdin,
}

static HOST: Mutex<Option<Host>> = Mutex::new(None);

/// Send one command line to the host, starting it if needed.
pub(crate) fn host_send(line: &str) -> Result<()> {
    let mut guard = HOST.lock().unwrap_or_else(|e| e.into_inner());
    for attempt in 0..2 {
        if guard.as_mut().is_none_or(|h| h.child.try_wait().ok().flatten().is_some()) {
            *guard = Some(spawn()?);
        }
        let h = guard.as_mut().expect("host just started");
        if writeln!(h.stdin, "{line}").and_then(|_| h.stdin.flush()).is_ok() {
            return Ok(());
        }
        *guard = None;
        if attempt == 1 {
            bail!("the overlay host stopped");
        }
    }
    Ok(())
}

fn spawn() -> Result<Host> {
    let exe = std::env::current_exe().context("finding this executable")?;
    let mut child = Command::new(exe)
        .arg(HOST_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the overlay host")?;
    let stdin = child.stdin.take().context("overlay host stdin")?;
    Ok(Host { child, stdin })
}

/// Until when (ms since epoch) the cursor is showing: while it is, moving
/// the mouse yourself stops the agent (see [`crate::stop`]).
static SHOWING_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The agent cursor is on screen (looked at something in the last 1.6 s).
pub(crate) fn showing() -> bool {
    now_ms() < SHOWING_UNTIL.load(std::sync::atomic::Ordering::SeqCst)
}

/// Handle to the agent cursor. Dropping it fades the cursor out.
pub struct Overlay;

impl Overlay {
    pub fn start() -> Result<Self> {
        host_send("idle")?;
        Ok(Overlay)
    }

    /// Glide to a screen point (global display points, top-left origin).
    pub fn look_at(&self, x: i32, y: i32) {
        SHOWING_UNTIL.store(now_ms() + 1600, std::sync::atomic::Ordering::SeqCst);
        let _ = host_send(&format!("look {x} {y}"));
    }

    /// Fade out now.
    pub fn idle(&self) {
        SHOWING_UNTIL.store(0, std::sync::atomic::Ordering::SeqCst);
        let _ = host_send("idle");
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        let _ = host_send("idle");
    }
}

/// Nothing to do: the pointer is hidden by the host process and comes back
/// when it shows it again or exits.
pub fn restore_system_cursor() {}

/// If this process was started as the overlay host, run it and exit.
pub fn run_host_if_requested() {
    if std::env::args().nth(1).as_deref() == Some(HOST_ARG) {
        host::run();
        std::process::exit(0);
    }
}

/// A command for the host.
#[derive(Debug, PartialEq)]
enum Cmd {
    Look(f64, f64),
    Idle,
    Glow(crate::glow::GlowMode),
    Caption(crate::caption::CaptionKind, String),
    CaptionHide(u64),
    Quit,
}

fn parse(line: &str) -> Option<Cmd> {
    // "caption <kind> <text…>": the text runs to the end of the line.
    if let Some(rest) = line.strip_prefix("caption ") {
        let (kind, text) = rest.split_once(' ').unwrap_or((rest, ""));
        return crate::caption::CaptionKind::parse(kind).map(|k| Cmd::Caption(k, text.trim().to_string()));
    }
    let mut w = line.split_whitespace();
    match w.next()? {
        "look" => Some(Cmd::Look(w.next()?.parse().ok()?, w.next()?.parse().ok()?)),
        "idle" => Some(Cmd::Idle),
        "glow" => crate::glow::GlowMode::parse(w.next()?).map(Cmd::Glow),
        "caption-hide" => Some(Cmd::CaptionHide(w.next()?.parse().ok()?)),
        "quit" => Some(Cmd::Quit),
        _ => None,
    }
}

mod host {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent, NSScreen, NSScreenSaverWindowLevel, NSView,
        NSWindow, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CFData, CFRetained, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGBitmapInfo, CGColor, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage};
    use objc2_foundation::NSTimer;
    use objc2_quartz_core::{CALayer, CATransaction};

    use super::{Cmd, parse};
    use crate::caption::CaptionView;
    use crate::glow::{GlowState, Painter, Strip};

    // Sizes are Windows' pixels at 96 DPI, taken as points here.
    /// Ripple layer size (room for the wave).
    const BASE_SIZE: f64 = 104.0;
    /// Ripples that can play at once (each keeps fading where it started while
    /// the dot moves on).
    const RIPPLE_POOL: usize = 3;
    /// Ripple length, seconds.
    const RIPPLE: f32 = 0.6;
    /// Fade out after this long without a new target.
    const IDLE_AFTER: Duration = Duration::from_millis(1600);
    /// Spring stiffness (rad/s) of the glide; critically damped, settles in ~250 ms.
    const OMEGA: f64 = 18.0;
    /// premultiplied first + 32-bit little-endian: B G R A in memory, like Windows' DIBs.
    const BGRA: u32 = 2 | (2 << 12);

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayHideCursor(display: u32) -> i32;
        fn CGDisplayShowCursor(display: u32) -> i32;
        // Private, but long-standing and widely used: lets a background app
        // hide the pointer (otherwise only the active app can).
        fn CGSMainConnectionID() -> i32;
        fn CGSSetConnectionProperty(cid: i32, target: i32, key: *const c_void, value: *const c_void) -> i32;
        fn CGBitmapContextCreate(data: *mut c_void, w: usize, h: usize, bpc: usize, bpr: usize, space: *const CGColorSpace, info: u32) -> *mut c_void;
        fn CGContextDrawImage(c: *mut c_void, rect: CGRect, image: *const CGImage);
        fn CGContextRelease(c: *mut c_void);
    }

    struct Screen {
        /// Frame in AppKit coordinates (bottom-left origin of the main screen).
        frame: CGRect,
        scale: f64,
        window: Retained<NSWindow>,
        painter: Painter,
        strips: Vec<Strip>,
        strip_layers: Vec<Retained<CALayer>>,
        dot: Retained<CALayer>,
        ripple_layers: Vec<Retained<CALayer>>,
        glow_shown: bool,
    }

    /// One lens ripple: where it plays, what was under it, and when it started.
    struct Ripple {
        /// Centre, AX coordinates.
        x: f64,
        y: f64,
        screen: usize,
        start: Instant,
        /// Side of the square, pixels.
        n: usize,
        /// The screen under it (B G R A), captured below the overlay.
        bg: Vec<u32>,
        out: Vec<u32>,
    }

    struct State {
        rx: Receiver<Cmd>,
        screens: Vec<Screen>,
        /// Height of the main screen: AX (top-left) <-> AppKit (bottom-left).
        main_height: f64,
        // The dot, in AX coordinates.
        pos: (f64, f64),
        vel: (f64, f64),
        target: (f64, f64),
        alpha: f32,
        want_visible: bool,
        last_look: Instant,
        ripple_pending: bool,
        last_ripple: Option<Instant>,
        ripples: Vec<Option<Ripple>>,
        glow: GlowState,
        start: Instant,
        prev: Instant,
        /// The user's pointer is hidden by us.
        pointer_hidden: bool,
        last_mouse: (f64, f64),
        /// The live caption, at the top of the main screen.
        caption: Option<CaptionView>,
    }

    /// Hide or show the user's pointer (one pointer on screen at a time).
    fn set_pointer_hidden(hidden: bool) {
        unsafe {
            if hidden {
                let key = objc2_core_foundation::CFString::from_static_str("SetsCursorInBackground");
                let yes = objc2_core_foundation::CFBoolean::new(true);
                let cid = CGSMainConnectionID();
                CGSSetConnectionProperty(cid, cid, (&*key as *const objc2_core_foundation::CFString).cast(), (yes as *const objc2_core_foundation::CFBoolean).cast());
                CGDisplayHideCursor(CGMainDisplayID());
            } else {
                CGDisplayShowCursor(CGMainDisplayID());
            }
        }
    }

    fn layer(parent: &CALayer, scale: f64) -> Retained<CALayer> {
        let l = CALayer::new();
        l.setContentsScale(scale);
        l.setOpacity(0.0);
        parent.addSublayer(&l);
        l
    }

    pub fn run() {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let (tx, rx) = channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if let Some(c) = parse(&line) {
                    let _ = tx.send(c);
                }
            }
            // The parent is gone.
            let _ = tx.send(Cmd::Quit);
        });

        let screens_arr = NSScreen::screens(mtm);
        let main_height = screens_arr.iter().next().map(|s| s.frame().size.height).unwrap_or(0.0);
        let capture_ok = std::env::var_os("WINGSUIT_OVERLAY_CAPTURE").is_some_and(|v| v == "1");
        let mut screens = Vec::new();
        let mut caption = None;
        for screen in screens_arr.iter() {
            let frame = screen.frame();
            let scale = screen.backingScaleFactor();
            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), frame, NSWindowStyleMask::Borderless, NSBackingStoreType::Buffered, false)
            };
            unsafe { window.setReleasedWhenClosed(false) };
            window.setOpaque(false);
            window.setBackgroundColor(Some(&NSColor::clearColor()));
            window.setIgnoresMouseEvents(true);
            window.setHasShadow(false);
            window.setLevel(NSScreenSaverWindowLevel);
            window.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::IgnoresCycle
                    | NSWindowCollectionBehavior::FullScreenAuxiliary,
            );
            // Keep the overlay out of screenshots (the smart brain's included),
            // unless WINGSUIT_OVERLAY_CAPTURE=1 (for recording demos).
            if !capture_ok {
                window.setSharingType(NSWindowSharingType::None);
            }
            let view = NSView::initWithFrame(NSView::alloc(mtm), CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: frame.size });
            view.setWantsLayer(true);
            window.setContentView(Some(&view));
            window.orderFrontRegardless();
            let Some(root) = view.layer() else { continue };

            let painter = Painter::new((frame.size.width * scale) as i32, (frame.size.height * scale) as i32, scale as f32);
            let strips = painter.strips();
            let strip_layers = strips.iter().map(|_| layer(&root, scale)).collect();
            let ripple_layers = (0..RIPPLE_POOL).map(|_| layer(&root, scale)).collect();
            // Created last so it sits above the ripples. A plain white disc: no border, no shadow.
            let dot = layer(&root, scale);
            dot.setBackgroundColor(Some(&CGColor::new_srgb(1.0, 1.0, 1.0, 1.0)));
            // The caption sits on top of everything, on the main screen.
            if screens.is_empty() {
                caption = Some(CaptionView::new(&root, frame, screen.visibleFrame(), scale));
            }

            screens.push(Screen { frame, scale, window, painter, strips, strip_layers, dot, ripple_layers, glow_shown: false });
        }

        let now = Instant::now();
        let state = Rc::new(RefCell::new(State {
            rx,
            screens,
            main_height,
            pos: (0.0, 0.0),
            vel: (0.0, 0.0),
            target: (0.0, 0.0),
            alpha: 0.0,
            want_visible: false,
            last_look: now,
            ripple_pending: false,
            last_ripple: None,
            ripples: (0..RIPPLE_POOL).map(|_| None).collect(),
            glow: GlowState::new(),
            start: now,
            prev: now,
            pointer_hidden: false,
            last_mouse: (0.0, 0.0),
            caption,
        }));
        let tick = RcBlock::new(move |_t: NonNull<NSTimer>| state.borrow_mut().tick());
        let _timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0 / 60.0, true, &tick) };
        app.run();
    }

    impl State {
        /// AX point -> (screen index, point in that screen's layer).
        fn locate(&self, x: f64, y: f64) -> Option<(usize, CGPoint)> {
            let (nx, ny) = (x, self.main_height - y);
            let i = self.screens.iter().position(|s| {
                let f = s.frame;
                nx >= f.origin.x && nx < f.origin.x + f.size.width && ny >= f.origin.y && ny < f.origin.y + f.size.height
            })?;
            let f = self.screens[i].frame;
            Some((i, CGPoint { x: nx - f.origin.x, y: ny - f.origin.y }))
        }

        fn mouse(&self) -> (f64, f64) {
            let p = NSEvent::mouseLocation();
            (p.x, self.main_height - p.y)
        }

        fn tick(&mut self) {
            let now = Instant::now();
            let clock = now.duration_since(self.start).as_secs_f64();
            while let Ok(cmd) = self.rx.try_recv() {
                match cmd {
                    Cmd::Look(x, y) => {
                        if self.alpha < 0.05 {
                            // Appear where the user's cursor is, then glide away from it.
                            self.pos = self.mouse();
                            self.vel = (0.0, 0.0);
                        }
                        // Same spot again (looked at while thinking, then acted on):
                        // don't ripple twice.
                        let same = (x - self.target.0).abs() < 3.0 && (y - self.target.1).abs() < 3.0;
                        if !same || self.alpha < 0.05 {
                            self.ripple_pending = true;
                        }
                        self.target = (x, y);
                        self.want_visible = true;
                        self.last_look = now;
                        if !self.pointer_hidden {
                            set_pointer_hidden(true);
                            self.pointer_hidden = true;
                        }
                    }
                    Cmd::Idle => self.want_visible = false,
                    Cmd::Glow(m) => self.glow.set(m, clock),
                    Cmd::Caption(kind, text) => {
                        if let Some(c) = self.caption.as_mut() {
                            c.show(text, kind);
                        }
                    }
                    Cmd::CaptionHide(ms) => {
                        if let Some(c) = self.caption.as_mut() {
                            c.hide_after(Duration::from_millis(ms), now);
                        }
                    }
                    Cmd::Quit => {
                        if self.pointer_hidden {
                            set_pointer_hidden(false);
                        }
                        std::process::exit(0)
                    }
                }
            }
            // The user moved the mouse (not to where the agent is clicking): their
            // pointer comes back at once (the agent itself is stopped by its
            // process, see crate::stop).
            let mouse = self.mouse();
            let moved = (mouse.0 - self.last_mouse.0).abs() + (mouse.1 - self.last_mouse.1).abs() > 3.0;
            let ours = (mouse.0 - self.target.0).abs() < 4.0 && (mouse.1 - self.target.1).abs() < 4.0;
            if moved && !ours && self.want_visible && now.duration_since(self.last_look) > Duration::from_millis(50) {
                self.want_visible = false;
                if self.pointer_hidden {
                    set_pointer_hidden(false);
                    self.pointer_hidden = false;
                }
            }
            self.last_mouse = mouse;
            if self.want_visible && now.duration_since(self.last_look) > IDLE_AFTER {
                self.want_visible = false;
            }
            let dt = now.duration_since(self.prev).as_secs_f64().min(0.05);
            self.prev = now;

            // Critically damped spring: eases in and out, never overshoots.
            // Integrated in small sub-steps so it stays stable at any frame rate.
            let steps = ((dt / 0.004).ceil() as usize).max(1);
            let h = dt / steps as f64;
            for _ in 0..steps {
                let ax = OMEGA * OMEGA * (self.target.0 - self.pos.0) - 2.0 * OMEGA * self.vel.0;
                let ay = OMEGA * OMEGA * (self.target.1 - self.pos.1) - 2.0 * OMEGA * self.vel.1;
                self.vel.0 += ax * h;
                self.vel.1 += ay * h;
                self.pos.0 += self.vel.0 * h;
                self.pos.1 += self.vel.1 * h;
            }
            let fade = if self.want_visible { 6.0 } else { 3.0 };
            self.alpha = (self.alpha + if self.want_visible { dt as f32 * fade } else { -dt as f32 * fade }).clamp(0.0, 1.0);

            // Launch a ripple as the dot lands (not after its glide has died out).
            if self.ripple_pending && self.alpha > 0.0 {
                let dist = (self.target.0 - self.pos.0).abs() + (self.target.1 - self.pos.1).abs();
                let speed = self.vel.0.abs() + self.vel.1.abs();
                if dist < 6.0 && speed < 400.0 {
                    self.ripple_pending = false;
                    if let Some(r) = self.capture_ripple(self.target, now) {
                        // A free slot, else recycle the oldest.
                        let idx = self.ripples.iter().position(Option::is_none).unwrap_or_else(|| {
                            (0..RIPPLE_POOL).min_by_key(|&i| self.ripples[i].as_ref().map(|r| r.start)).unwrap_or(0)
                        });
                        self.ripples[idx] = Some(r);
                        self.last_ripple = Some(now);
                    }
                }
            }
            // Faded out: the user's pointer comes back.
            if self.alpha <= 0.0 && self.pointer_hidden {
                set_pointer_hidden(false);
                self.pointer_hidden = false;
            }
            let (galpha, sweep, energy, ripple) = self.glow.step(dt as f32, clock);

            CATransaction::begin();
            CATransaction::setDisableActions(true);
            self.draw_dot(now, clock as f32);
            self.draw_ripples(now);
            self.draw_glow(clock as f32, galpha, sweep, energy, ripple);
            if let Some(c) = self.caption.as_mut() {
                c.tick(dt as f32, clock as f32, now);
            }
            CATransaction::commit();
        }

        /// The dot: a borderless white disc that breathes slightly, brighter for
        /// a moment when a ripple starts.
        fn draw_dot(&self, now: Instant, t: f32) {
            let at = self.locate(self.pos.0, self.pos.1);
            for (i, s) in self.screens.iter().enumerate() {
                match at {
                    Some((j, p)) if j == i && self.alpha > 0.0 => {
                        let breathe = (t * 3.0).sin() * 0.5 + 0.5;
                        let r = 8.0 + breathe as f64 * 0.6;
                        let since = self.last_ripple.map(|s| now.duration_since(s).as_secs_f32() / RIPPLE).unwrap_or(1.0);
                        let flash = if (0.0..0.4).contains(&since) { (since / 0.4 * std::f32::consts::PI).sin() * 0.25 } else { 0.0 };
                        s.dot.setBounds(CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: r * 2.0, height: r * 2.0 } });
                        s.dot.setCornerRadius(r);
                        s.dot.setPosition(p);
                        s.dot.setOpacity((0.6 + flash).min(1.0) * self.alpha);
                    }
                    _ => s.dot.setOpacity(0.0),
                }
            }
        }

        /// What's on screen under a ripple centred at `c` (AX coordinates),
        /// captured below the overlay window so the dot isn't in it.
        fn capture_ripple(&self, c: (f64, f64), now: Instant) -> Option<Ripple> {
            let (screen, _) = self.locate(c.0, c.1)?;
            let s = &self.screens[screen];
            let n = (BASE_SIZE * s.scale).round() as usize;
            let mut bg = vec![0u32; n * n];
            let half = BASE_SIZE / 2.0;
            let rect = CGRect { origin: CGPoint { x: c.0 - half, y: c.1 - half }, size: CGSize { width: BASE_SIZE, height: BASE_SIZE } };
            // kCGWindowListOptionOnScreenBelowWindow, kCGWindowImageBestResolution
            #[allow(deprecated)]
            let img = objc2_core_graphics::CGWindowListCreateImage(
                rect,
                objc2_core_graphics::CGWindowListOption(1 << 2),
                s.window.windowNumber() as u32,
                objc2_core_graphics::CGWindowImageOption(1 << 3),
            );
            // Without Screen Recording access there's nothing to bend: the wave
            // is drawn from its sheen alone.
            if let (Some(img), Some(space)) = (img, CGColorSpace::new_device_rgb()) {
                unsafe {
                    let ctx = CGBitmapContextCreate(bg.as_mut_ptr().cast(), n, n, 8, n * 4, &*space, BGRA);
                    if !ctx.is_null() {
                        let full = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: n as f64, height: n as f64 } };
                        CGContextDrawImage(ctx, full, &*img);
                        CGContextRelease(ctx);
                    }
                }
            }
            Some(Ripple { x: c.0, y: c.1, screen, start: now, n, bg, out: vec![0; n * n] })
        }

        fn draw_ripples(&mut self, now: Instant) {
            for s in &self.screens {
                for l in &s.ripple_layers {
                    l.setOpacity(0.0);
                }
            }
            for k in 0..RIPPLE_POOL {
                let Some(r) = self.ripples[k].as_mut() else { continue };
                let p = now.duration_since(r.start).as_secs_f32() / RIPPLE;
                if p >= 1.0 {
                    self.ripples[k] = None;
                    continue;
                }
                let s = &self.screens[r.screen];
                paint_ripple(r, p, s.scale as f32);
                let Some(img) = image(&r.out, r.n as i32, r.n as i32) else { continue };
                let (nx, ny) = (r.x - s.frame.origin.x, self.main_height - r.y - s.frame.origin.y);
                let l = &s.ripple_layers[k];
                l.setFrame(CGRect { origin: CGPoint { x: nx - BASE_SIZE / 2.0, y: ny - BASE_SIZE / 2.0 }, size: CGSize { width: BASE_SIZE, height: BASE_SIZE } });
                unsafe { l.setContents(Some(&*(&*img as *const CGImage as *const AnyObject))) };
                l.setOpacity(1.0);
            }
        }

        fn draw_glow(&mut self, t: f32, galpha: f32, sweep: f32, energy: f32, ripple: Option<f32>) {
            for (i, s) in self.screens.iter_mut().enumerate() {
                // The ripple plays on the main screen only, behind the caption.
                if galpha <= 0.0 || (ripple.is_some() && i != 0) {
                    if s.glow_shown {
                        for l in &s.strip_layers {
                            l.setOpacity(0.0);
                            unsafe { l.setContents(None) };
                        }
                        s.glow_shown = false;
                    }
                    continue;
                }
                s.glow_shown = true;
                let height_pt = s.frame.size.height;
                for (strip, l) in s.strips.iter_mut().zip(&s.strip_layers) {
                    s.painter.paint(strip, t, sweep, energy, ripple);
                    let Some(img) = image(&strip.pixels, strip.w, strip.h) else { continue };
                    let (x, y, w, h) = (strip.x as f64 / s.scale, strip.y as f64 / s.scale, strip.w as f64 / s.scale, strip.h as f64 / s.scale);
                    l.setFrame(CGRect { origin: CGPoint { x, y: height_pt - y - h }, size: CGSize { width: w, height: h } });
                    unsafe { l.setContents(Some(&*(&*img as *const CGImage as *const AnyObject))) };
                    l.setOpacity(galpha);
                }
            }
        }
    }

    /// The lens ripple, ported from Windows' \`RippleLayer::paint\`: a smooth
    /// bump travels outwards and bends the captured screen beneath it like
    /// light through water, with soft light across its crest. No outlines;
    /// fades in, then out. \`p\` is progress (0..1).
    fn paint_ripple(rp: &mut Ripple, p: f32, px_per_pt: f32) {
        let n = rp.n;
        let s = n as f32;
        // Windows' numbers are pixels at 96 DPI: one point here.
        let scale = px_per_pt;
        let c = s / 2.0;
        let r = 8.3 * scale; // the dot's radius: the wave is born just outside it
        let e = 1.0 - (1.0 - p).powi(3); // ease-out cubic
        let radius = r + (5.0 + e * 15.0) * scale; // travels ~15 pt
        let width = (5.0 + 3.5 * p) * scale; // full-bodied, spreads as it travels
        let attack = (p / 0.15).min(1.0); // fade in over ~90 ms
        let attack = attack * attack * (3.0 - 2.0 * attack);
        let amp = attack * (1.0 - p).powf(1.4);

        let bg = &rp.bg;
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

        for y in 0..n {
            for x in 0..n {
                let (dx, dy) = (x as f32 + 0.5 - c, y as f32 + 0.5 - c);
                let d = (dx * dx + dy * dy).sqrt().max(1e-4);
                let u = (d - radius) / width;
                // (outside ±2.6 widths the bump is < 0.1%: skip the work)
                if u.abs() >= 2.6 {
                    rp.out[y * n + x] = 0;
                    continue;
                }
                let g = (-u * u).exp(); // bump profile
                let slope = -2.0 * u * g; // derivative: which side of the crest
                let mask = (g * 1.8).min(1.0) * amp.sqrt();
                if mask <= 0.004 {
                    rp.out[y * n + x] = 0;
                    continue;
                }
                let disp = slope * amp * 4.5 * scale; // lens bend
                let (b, gg, rr) = sample(x as f32 - dx / d * disp, y as f32 - dy / d * disp);
                let sheen = (g * amp * 14.0 + slope.max(0.0) * amp * 20.0).min(36.0);
                let a8 = (mask * 255.0).round() as u32;
                let ch = |v: f32| ((v + sheen).min(255.0) * mask).round() as u32;
                rp.out[y * n + x] = (a8 << 24) | (ch(rr) << 16) | (ch(gg) << 8) | ch(b);
            }
        }
    }

    /// Pixels (premultiplied B G R A) as an image.
    fn image(pixels: &[u32], w: i32, h: i32) -> Option<CFRetained<CGImage>> {
        if w <= 0 || h <= 0 {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(pixels.as_ptr().cast::<u8>(), pixels.len() * 4) };
        let data = CFData::from_bytes(bytes);
        let provider = CGDataProvider::with_cf_data(Some(&data))?;
        let space = CGColorSpace::new_device_rgb()?;
        unsafe {
            CGImage::new(
                w as usize,
                h as usize,
                8,
                32,
                w as usize * 4,
                Some(&space),
                CGBitmapInfo(BGRA),
                Some(&provider),
                std::ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::caption::CaptionKind;
    use crate::glow::GlowMode;

    #[test]
    fn host_commands() {
        assert_eq!(parse("look 120 -40"), Some(Cmd::Look(120.0, -40.0)));
        assert_eq!(parse("idle"), Some(Cmd::Idle));
        assert_eq!(parse("glow working"), Some(Cmd::Glow(GlowMode::Working)));
        assert_eq!(parse("glow sparkly"), None);
        assert_eq!(parse("glow ripple"), Some(Cmd::Glow(GlowMode::Ripple)));
        assert_eq!(parse("caption partial open  safari"), Some(Cmd::Caption(CaptionKind::Partial, "open  safari".into())));
        assert_eq!(parse("caption asking"), Some(Cmd::Caption(CaptionKind::Asking, String::new())));
        assert_eq!(parse("caption loud hi"), None);
        assert_eq!(parse("caption-hide 1500"), Some(Cmd::CaptionHide(1500)));
        assert_eq!(parse("look 1"), None);
        assert_eq!(parse(""), None);
    }
}