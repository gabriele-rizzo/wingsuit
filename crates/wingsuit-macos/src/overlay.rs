//! The agent's cursor: a translucent circle that glides to whatever the agent
//! is looking at, ripples when it lands, and fades out when idle. The system
//! cursor is never hidden on macOS.
//!
//! The cursor and the glow ([`crate::glow`]) are drawn by a small helper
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

/// Handle to the agent cursor. Dropping it fades the cursor out.
pub struct Overlay;

impl Overlay {
    pub fn start() -> Result<Self> {
        host_send("idle")?;
        Ok(Overlay)
    }

    /// Glide to a screen point (global display points, top-left origin).
    pub fn look_at(&self, x: i32, y: i32) {
        let _ = host_send(&format!("look {x} {y}"));
    }

    /// Fade out now.
    pub fn idle(&self) {
        let _ = host_send("idle");
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        let _ = host_send("idle");
    }
}

/// Nothing to restore: the system cursor is never hidden on macOS.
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
    Quit,
}

fn parse(line: &str) -> Option<Cmd> {
    let mut w = line.split_whitespace();
    match w.next()? {
        "look" => Some(Cmd::Look(w.next()?.parse().ok()?, w.next()?.parse().ok()?)),
        "idle" => Some(Cmd::Idle),
        "glow" => crate::glow::GlowMode::parse(w.next()?).map(Cmd::Glow),
        "quit" => Some(Cmd::Quit),
        _ => None,
    }
}

mod host {
    use std::cell::RefCell;
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSScreen, NSScreenSaverWindowLevel, NSView, NSWindow,
        NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CFData, CFRetained, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGBitmapInfo, CGColor, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage};
    use objc2_foundation::NSTimer;
    use objc2_quartz_core::{CALayer, CATransaction};

    use super::{Cmd, parse};
    use crate::glow::{GlowState, Painter, Strip};

    /// Dot diameter, points.
    const DOT: f64 = 22.0;
    /// Ripples that can play at once.
    const RIPPLE_POOL: usize = 3;
    /// Ripple length, seconds.
    const RIPPLE: f64 = 0.6;
    /// Fade out after this long without a new target.
    const IDLE_AFTER: Duration = Duration::from_millis(1600);
    /// Spring stiffness (rad/s) of the glide; critically damped, settles in ~250 ms.
    const OMEGA: f64 = 18.0;

    struct Screen {
        /// Frame in AppKit coordinates (bottom-left origin of the main screen).
        frame: CGRect,
        scale: f64,
        _window: Retained<NSWindow>,
        painter: Painter,
        strips: Vec<Strip>,
        strip_layers: Vec<Retained<CALayer>>,
        dot: Retained<CALayer>,
        ripples: Vec<Retained<CALayer>>,
        glow_shown: bool,
    }

    struct Ripple {
        x: f64,
        y: f64,
        start: Instant,
    }

    struct State {
        rx: Receiver<Cmd>,
        screens: Vec<Screen>,
        /// Height of the main screen: AX (top-left) <-> AppKit (bottom-left).
        main_height: f64,
        // The dot, in AX coordinates.
        pos: (f64, f64),
        vel: (f64, f64),
        target: Option<(f64, f64)>,
        dot_alpha: f64,
        last_look: Option<Instant>,
        idle_requested: bool,
        ripple_pending: bool,
        ripples: Vec<Ripple>,
        glow: GlowState,
        start: Instant,
        prev: Instant,
    }

    fn color(r: f64, g: f64, b: f64, a: f64) -> CFRetained<CGColor> {
        CGColor::new_srgb(r, g, b, a)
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
        let mut screens = Vec::new();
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
            if std::env::var_os("WINGSUIT_OVERLAY_CAPTURE").is_none_or(|v| v != "1") {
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

            let ripples = (0..RIPPLE_POOL)
                .map(|_| {
                    let r = layer(&root, scale);
                    r.setBorderWidth(2.0);
                    r.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.9)));
                    r
                })
                .collect();
            let dot = layer(&root, scale);
            dot.setBounds(CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: DOT, height: DOT } });
            dot.setCornerRadius(DOT / 2.0);
            dot.setBackgroundColor(Some(&color(1.0, 1.0, 1.0, 0.28)));
            dot.setBorderWidth(2.0);
            dot.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.95)));
            dot.setShadowColor(Some(&color(0.0, 0.0, 0.0, 1.0)));
            dot.setShadowOpacity(0.35);
            dot.setShadowRadius(4.0);
            dot.setShadowOffset(CGSize { width: 0.0, height: -1.0 });

            screens.push(Screen { frame, scale, _window: window, painter, strips, strip_layers, dot, ripples, glow_shown: false });
        }

        let now = Instant::now();
        let state = Rc::new(RefCell::new(State {
            rx,
            screens,
            main_height,
            pos: (0.0, 0.0),
            vel: (0.0, 0.0),
            target: None,
            dot_alpha: 0.0,
            last_look: None,
            idle_requested: true,
            ripple_pending: false,
            ripples: Vec::new(),
            glow: GlowState::new(),
            start: now,
            prev: now,
        }));
        let tick = RcBlock::new(move |_t: NonNull<NSTimer>| state.borrow_mut().tick());
        let _timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0 / 60.0, true, &tick) };
        app.run();
    }

    impl State {
        fn tick(&mut self) {
            let now = Instant::now();
            let clock = now.duration_since(self.start).as_secs_f64();
            while let Ok(cmd) = self.rx.try_recv() {
                match cmd {
                    Cmd::Look(x, y) => {
                        // Appearing: start where it's going instead of gliding in from afar.
                        if self.dot_alpha < 0.05 {
                            self.pos = (x, y);
                            self.vel = (0.0, 0.0);
                        }
                        self.target = Some((x, y));
                        self.last_look = Some(now);
                        self.idle_requested = false;
                        self.ripple_pending = true;
                    }
                    Cmd::Idle => self.idle_requested = true,
                    Cmd::Glow(m) => self.glow.set(m, clock),
                    Cmd::Quit => std::process::exit(0),
                }
            }
            let dt = now.duration_since(self.prev).as_secs_f64().min(0.05);
            self.prev = now;

            // Critically damped spring towards the target.
            if let Some((tx, ty)) = self.target {
                for (p, v, t) in [(&mut self.pos.0, &mut self.vel.0, tx), (&mut self.pos.1, &mut self.vel.1, ty)] {
                    let a = -2.0 * OMEGA * *v - OMEGA * OMEGA * (*p - t);
                    *v += a * dt;
                    *p += *v * dt;
                }
                let dist = ((self.pos.0 - tx).powi(2) + (self.pos.1 - ty).powi(2)).sqrt();
                let speed = (self.vel.0.powi(2) + self.vel.1.powi(2)).sqrt();
                // Ripple once the dot has landed.
                if self.ripple_pending && dist < 3.0 && speed < 80.0 {
                    self.ripple_pending = false;
                    self.ripples.push(Ripple { x: tx, y: ty, start: now });
                    if self.ripples.len() > RIPPLE_POOL {
                        self.ripples.remove(0);
                    }
                }
            }
            let visible = !self.idle_requested && self.last_look.is_some_and(|t| now.duration_since(t) < IDLE_AFTER);
            let target_alpha = if visible { 1.0 } else { 0.0 };
            let speed = if visible { 14.0 } else { 6.0 };
            self.dot_alpha += (target_alpha - self.dot_alpha) * (1.0 - (-dt * speed).exp());
            if self.dot_alpha < 0.01 && !visible {
                self.dot_alpha = 0.0;
            }
            self.ripples.retain(|r| now.duration_since(r.start).as_secs_f64() < RIPPLE);
            let (galpha, sweep, energy) = self.glow.step(dt as f32, clock);

            CATransaction::begin();
            CATransaction::setDisableActions(true);
            let main_height = self.main_height;
            // AX point -> (screen index, point in that screen's layer).
            let locate = |screens: &[Screen], x: f64, y: f64| -> Option<(usize, CGPoint)> {
                let (nx, ny) = (x, main_height - y);
                screens.iter().position(|s| {
                    let f = s.frame;
                    nx >= f.origin.x && nx < f.origin.x + f.size.width && ny >= f.origin.y && ny < f.origin.y + f.size.height
                })
                .map(|i| (i, CGPoint { x: nx - screens[i].frame.origin.x, y: ny - screens[i].frame.origin.y }))
            };
            let dot_at = locate(&self.screens, self.pos.0, self.pos.1);
            for (i, s) in self.screens.iter().enumerate() {
                match dot_at {
                    Some((j, p)) if j == i && self.dot_alpha > 0.0 => {
                        s.dot.setPosition(p);
                        s.dot.setOpacity(self.dot_alpha as f32);
                    }
                    _ => s.dot.setOpacity(0.0),
                }
                for l in &s.ripples {
                    l.setOpacity(0.0);
                }
            }
            for (k, r) in self.ripples.iter().enumerate() {
                let Some((i, p)) = locate(&self.screens, r.x, r.y) else { continue };
                let t = (now.duration_since(r.start).as_secs_f64() / RIPPLE).clamp(0.0, 1.0);
                let ease = 1.0 - (1.0 - t).powi(3);
                let radius = DOT / 2.0 + 30.0 * ease;
                let l = &self.screens[i].ripples[k % RIPPLE_POOL];
                l.setBounds(CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: radius * 2.0, height: radius * 2.0 } });
                l.setCornerRadius(radius);
                l.setPosition(p);
                l.setOpacity((0.85 * (1.0 - t).powf(1.5)) as f32);
            }
            let t = clock as f32;
            for s in &mut self.screens {
                if galpha <= 0.0 {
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
                    s.painter.paint(strip, t, sweep, energy);
                    let Some(img) = image(strip) else { continue };
                    let (x, y, w, h) = (strip.x as f64 / s.scale, strip.y as f64 / s.scale, strip.w as f64 / s.scale, strip.h as f64 / s.scale);
                    l.setFrame(CGRect { origin: CGPoint { x, y: height_pt - y - h }, size: CGSize { width: w, height: h } });
                    let obj = &*img as *const CGImage as *const AnyObject;
                    unsafe { l.setContents(Some(&*obj)) };
                    l.setOpacity(galpha);
                }
            }
            CATransaction::commit();
        }
    }

    /// A strip's pixels as an image (premultiplied BGRA).
    fn image(s: &Strip) -> Option<CFRetained<CGImage>> {
        if s.w <= 0 || s.h <= 0 {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(s.pixels.as_ptr().cast::<u8>(), s.pixels.len() * 4) };
        let data = CFData::from_bytes(bytes);
        let provider = CGDataProvider::with_cf_data(Some(&data))?;
        let space = CGColorSpace::new_device_rgb()?;
        // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little
        let info = CGBitmapInfo(2 | (2 << 12));
        unsafe {
            CGImage::new(
                s.w as usize,
                s.h as usize,
                8,
                32,
                s.w as usize * 4,
                Some(&space),
                info,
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
    use crate::glow::GlowMode;

    #[test]
    fn host_commands() {
        assert_eq!(parse("look 120 -40"), Some(Cmd::Look(120.0, -40.0)));
        assert_eq!(parse("idle"), Some(Cmd::Idle));
        assert_eq!(parse("glow working"), Some(Cmd::Glow(GlowMode::Working)));
        assert_eq!(parse("glow sparkly"), None);
        assert_eq!(parse("look 1"), None);
        assert_eq!(parse(""), None);
    }
}