//! The tray icon (macOS: menu-bar item) and its menu.
//!
//! The icon shows what Wingsuit is doing: the logo when idle, the glow's
//! iridescent halftone hugging it while it listens (livelier while it
//! works), its outline when paused, amber when something is wrong. The
//! logo is drawn in "difference" colour against the taskbar
//! (sampled from the screen) or menu bar (its appearance), so it reads on
//! dark, light and accent-coloured bars; on macOS the idle and paused icons
//! are template images, tinted by the system. Left click opens the window;
//! right click the menu, whose first line says what's going on.

use std::time::Instant;

use anyhow::Result;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Idle,
    Listening,
    Working,
    Paused,
    Error,
}

pub enum TrayAction {
    Open,
    TogglePause,
    StopTask,
    WakeWord(bool),
    AgentCursor(bool),
    ConfirmRisky(bool),
    OpenLog,
    Quit,
}

/// The menu's check items, as the settings say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Toggles {
    pub wake_word: bool,
    pub agent_cursor: bool,
    pub confirm_risky: bool,
}

pub struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    open: MenuId,
    pause: MenuItem,
    stop: MenuItem,
    wake: CheckMenuItem,
    cursor: CheckMenuItem,
    confirm: CheckMenuItem,
    log: MenuId,
    quit: MenuId,
    shown: Option<(TrayState, (u8, u8, u8), u32)>,
    text: String,
    taskbar: (u8, u8, u8),
    taskbar_checked: Option<Instant>,
    start: Instant,
}

// ---- drawing ------------------------------------------------------------------

/// The glow's palette.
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

/// Blend `c` over the pixel at `i` with coverage `a` (straight alpha).
fn over(rgba: &mut [u8], i: usize, c: (f32, f32, f32), a: f32) {
    if a <= 0.0 {
        return;
    }
    let da = rgba[i + 3] as f32 / 255.0;
    let oa = a + da * (1.0 - a);
    for (k, v) in [c.0, c.1, c.2].into_iter().enumerate() {
        let d = rgba[i + k] as f32;
        rgba[i + k] = ((v * a + d * da * (1.0 - a)) / oa.max(1e-6)).round().clamp(0.0, 255.0) as u8;
    }
    rgba[i + 3] = (oa * 255.0).round() as u8;
}

/// The icon's size in pixels (macOS shows it at 16-18 pt: this is the 2x).
const N: usize = 32;
/// Halftone cell size, in pixels.
const CELL: f32 = 2.4;
const CELLS: usize = (N as f32 / CELL) as usize + 1;

/// The logo, rasterized once: big (idle, paused, error) and smaller with
/// room for the halftone halo (listening, working), plus each halo cell's
/// distance from the small logo's outside.
struct Marks {
    big: Vec<f32>,
    /// Paused: the big logo's outline.
    outline: Vec<f32>,
    small: Vec<f32>,
    halo: Vec<f32>,
}

/// Logo heights in pixels: alone, and inside the halo.
const BIG: f32 = 25.0;
const SMALL: f32 = 19.0;

fn marks() -> &'static Marks {
    static MARKS: std::sync::OnceLock<Marks> = std::sync::OnceLock::new();
    MARKS.get_or_init(|| {
        let c = N as f32 / 2.0;
        let big = crate::logo::coverage(N, N, c, c, BIG);
        let small = crate::logo::coverage(N, N, c, c, SMALL);
        // Distance from (x, y) to the nearest pixel of `inside` (centres).
        let near = |x: f32, y: f32, inside: &dyn Fn(usize) -> bool| {
            (0..N * N).filter(|&i| inside(i)).map(|i| ((x - (i % N) as f32 - 0.5).powi(2) + (y - (i / N) as f32 - 0.5).powi(2)).sqrt()).fold(f32::MAX, f32::min)
        };
        // Outline: the logo's pixels that are near its outside.
        let outline = (0..N * N)
            .map(|i| {
                let (x, y) = ((i % N) as f32 + 0.5, (i / N) as f32 + 0.5);
                let d = near(x, y, &|j| big[j] < 0.5);
                big[i] * (2.3 - d).clamp(0.0, 1.0)
            })
            .collect();
        // The halo keeps out of the notch under the kite top: distances are
        // to the small logo with each row filled between its ends.
        let mut filled = vec![false; N * N];
        for y in 0..N {
            let row = &small[y * N..(y + 1) * N];
            if let (Some(l), Some(r)) = (row.iter().position(|&a| a >= 0.5), row.iter().rposition(|&a| a >= 0.5)) {
                filled[y * N + l..=y * N + r].fill(true);
            }
        }
        let halo = (0..CELLS * CELLS)
            .map(|i| {
                let (x, y) = (((i % CELLS) as f32 + 0.5) * CELL, ((i / CELLS) as f32 + 0.5) * CELL);
                near(x, y, &|j| filled[j])
            })
            .collect();
        Marks { big, outline, small, halo }
    })
}

/// The icon for `state` at time `t`, against a taskbar of colour `bg`.
pub fn render(state: TrayState, t: f32, bg: (u8, u8, u8)) -> Vec<u8> {
    let marks = marks();
    let mut rgba = vec![0u8; N * N * 4];
    let c = N as f32 / 2.0;
    // Difference: white minus the taskbar.
    let diff = (255.0 - bg.0 as f32, 255.0 - bg.1 as f32, 255.0 - bg.2 as f32);
    // Halftone halo hugging the logo's shape (listening, working).
    if matches!(state, TrayState::Listening | TrayState::Working) {
        let working = state == TrayState::Working;
        for gy in 0..CELLS {
            for gx in 0..CELLS {
                let d = marks.halo[gy * CELLS + gx];
                if !(1.4..=6.5).contains(&d) {
                    continue;
                }
                let (px, py) = ((gx as f32 + 0.5) * CELL, (gy as f32 + 0.5) * CELL);
                let angle = (py - c).atan2(px - c) / std::f32::consts::TAU;
                // A tight halo just outside the logo.
                let halo = (-((d - 3.4) / 1.6).powi(2)).exp();
                let speed = if working { 1.6 } else { 0.5 };
                let wave = 0.6 + 0.4 * ((angle * 3.0 - t * speed) * std::f32::consts::TAU).sin();
                let i = (halo * wave * if working { 1.0 } else { 0.85 }).min(1.0);
                let r = 0.95 * i.sqrt();
                if r < 0.3 {
                    continue;
                }
                let col = palette(angle + t * if working { 0.25 } else { 0.08 });
                for y in (py - 2.0) as i32..=(py + 2.0) as i32 {
                    for x in (px - 2.0) as i32..=(px + 2.0) as i32 {
                        if x < 0 || y < 0 || x >= N as i32 || y >= N as i32 {
                            continue;
                        }
                        let dd = ((x as f32 + 0.5 - px).powi(2) + (y as f32 + 0.5 - py).powi(2)).sqrt();
                        let a = (r - dd + 0.5).clamp(0.0, 1.0) * (0.55 + 0.45 * i);
                        over(&mut rgba, (y as usize * N + x as usize) * 4, col, a);
                    }
                }
            }
        }
    }
    // The logo.
    let (col, mark) = match state {
        TrayState::Error => ((251.0, 191.0, 36.0), &marks.big),
        TrayState::Paused => (diff, &marks.outline),
        TrayState::Listening | TrayState::Working => (diff, &marks.small),
        TrayState::Idle => (diff, &marks.big),
    };
    for (i, a) in mark.iter().enumerate() {
        over(&mut rgba, i * 4, col, *a);
    }
    rgba
}
/// Drawn as a template image: the system tints it (macOS idle and paused).
fn template(state: TrayState) -> bool {
    platform::TEMPLATE_ICONS && matches!(state, TrayState::Idle | TrayState::Paused)
}

/// The icon for `state` as it's handed to the system.
fn icon(state: TrayState, t: f32, bar: (u8, u8, u8)) -> Result<Icon> {
    // A template's colour doesn't matter, only its alpha: draw it black.
    let bg = if template(state) { (255, 255, 255) } else { bar };
    Ok(Icon::from_rgba(render(state, t, bg), N as u32, N as u32)?)
}

/// Show `icon` on the tray, as a template image where that applies.
fn set_icon(tray: &TrayIcon, icon: Icon, template: bool) {
    #[cfg(target_os = "macos")]
    if template {
        let _ = tray.set_icon_templated(Some(icon));
        return;
    }
    let _ = template;
    let _ = tray.set_icon(Some(icon));
}

// ---- the tray -------------------------------------------------------------------

impl Tray {
    pub fn new(toggles: Toggles) -> Result<Self> {
        let menu = Menu::new();
        let status = MenuItem::new("Starting…", false, None);
        let open = MenuItem::new("Open Wingsuit", true, None);
        let pause = MenuItem::new("Pause listening", true, None);
        let stop = MenuItem::new("Stop current task", false, None);
        let wake = CheckMenuItem::new("Listen for \"Hey Wingsuit\"", true, toggles.wake_word, None);
        let cursor = CheckMenuItem::new("Show the agent cursor", true, toggles.agent_cursor, None);
        let confirm = CheckMenuItem::new("Ask before risky clicks", true, toggles.confirm_risky, None);
        let log = MenuItem::new("Open log", true, None);
        let quit = MenuItem::new("Quit Wingsuit", true, None);
        menu.append(&status)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&open)?;
        menu.append(&pause)?;
        menu.append(&stop)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&wake)?;
        menu.append(&cursor)?;
        menu.append(&confirm)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&log)?;
        menu.append(&quit)?;
        let taskbar = platform::bar_color();
        let first = icon(TrayState::Idle, 0.0, taskbar)?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // Windows: left click opens the window, the menu is on the right
            // button. macOS: both open the menu, like every menu-bar item.
            .with_menu_on_left_click(platform::MENU_ON_LEFT_CLICK)
            .with_tooltip("Wingsuit")
            .with_icon(first)
            .build()?;
        // (macOS) As a template image.
        set_icon(&icon, self::icon(TrayState::Idle, 0.0, taskbar)?, template(TrayState::Idle));
        Ok(Self {
            icon,
            status,
            open: open.id().clone(),
            pause,
            stop,
            wake,
            cursor,
            confirm,
            log: log.id().clone(),
            quit: quit.id().clone(),
            shown: None,
            text: String::new(),
            taskbar,
            taskbar_checked: Some(Instant::now()),
            start: Instant::now(),
        })
    }

    /// Show `state` and the status line `text` (call ~8 times a second:
    /// listening and working animate).
    pub fn update(&mut self, state: TrayState, text: &str, toggles: Toggles) {
        if self.taskbar_checked.is_none_or(|t| t.elapsed().as_secs() >= 2) {
            self.taskbar = platform::bar_color();
            self.taskbar_checked = Some(Instant::now());
        }
        let t = self.start.elapsed().as_secs_f32();
        let animated = matches!(state, TrayState::Listening | TrayState::Working);
        let frame = if animated { (t * 8.0) as u32 } else { 0 };
        let key = (state, self.taskbar, frame);
        if self.shown != Some(key) {
            if let Ok(i) = icon(state, t, self.taskbar) {
                set_icon(&self.icon, i, template(state));
            }
            self.shown = Some(key);
        }
        if self.text != text {
            self.status.set_text(text);
            let tip: String = format!("Wingsuit: {text}").chars().take(120).collect();
            let _ = self.icon.set_tooltip(Some(tip));
            self.text = text.to_string();
        }
        self.pause.set_text(if state == TrayState::Paused { "Resume listening" } else { "Pause listening" });
        self.stop.set_enabled(state == TrayState::Working);
        if self.wake.is_checked() != toggles.wake_word {
            self.wake.set_checked(toggles.wake_word);
        }
        if self.cursor.is_checked() != toggles.agent_cursor {
            self.cursor.set_checked(toggles.agent_cursor);
        }
        if self.confirm.is_checked() != toggles.confirm_risky {
            self.confirm.set_checked(toggles.confirm_risky);
        }
    }

    /// Pending clicks.
    pub fn poll(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(e) = MenuEvent::receiver().try_recv() {
            if e.id == self.open {
                out.push(TrayAction::Open);
            } else if e.id == *self.pause.id() {
                out.push(TrayAction::TogglePause);
            } else if e.id == *self.stop.id() {
                out.push(TrayAction::StopTask);
            } else if e.id == *self.wake.id() {
                out.push(TrayAction::WakeWord(self.wake.is_checked()));
            } else if e.id == *self.cursor.id() {
                out.push(TrayAction::AgentCursor(self.cursor.is_checked()));
            } else if e.id == *self.confirm.id() {
                out.push(TrayAction::ConfirmRisky(self.confirm.is_checked()));
            } else if e.id == self.log {
                out.push(TrayAction::OpenLog);
            } else if e.id == self.quit {
                out.push(TrayAction::Quit);
            }
        }
        while let Ok(e) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e
                && !platform::MENU_ON_LEFT_CLICK
            {
                out.push(TrayAction::Open);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Development: `WINGSUIT_ICON_DIR=... cargo test -p wingsuit-app dump_icons -- --ignored`
    /// writes every state on a dark and a light menu bar (44 px: a 22 pt bar
    /// at 2x) as `tray-<state>-<bar>.png`, and all of them in one strip at
    /// 6x as `tray-strip-6x.png`.
    #[test]
    #[ignore]
    fn dump_icons() {
        let dir = std::path::PathBuf::from(std::env::var("WINGSUIT_ICON_DIR").expect("WINGSUIT_ICON_DIR"));
        let states = [TrayState::Idle, TrayState::Listening, TrayState::Working, TrayState::Paused, TrayState::Error];
        let bars = [("dark", (40u8, 40u8, 44u8)), ("light", (236, 236, 238))];
        let write = |name: &str, w: usize, h: usize, rgb: &[u8]| {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
            enc.set_color(png::ColorType::Rgb);
            enc.write_header().unwrap().write_image_data(rgb).unwrap();
        };
        // One state on one bar, `z` times bigger.
        let tile = |s: TrayState, bg: (u8, u8, u8), z: usize| {
            let (w, h) = (44 * z, 44 * z);
            let icon = render(s, 0.4, bg);
            let mut px = vec![0u8; w * h * 3];
            for y in 0..h {
                for x in 0..w {
                    let (ix, iy) = ((x / z) as i32 - 6, (y / z) as i32 - 6);
                    let a = if (0..N as i32).contains(&ix) && (0..N as i32).contains(&iy) { (iy as usize * N + ix as usize) * 4 } else { usize::MAX };
                    for (k, b) in [bg.0, bg.1, bg.2].into_iter().enumerate() {
                        px[(y * w + x) * 3 + k] = if a == usize::MAX {
                            b
                        } else {
                            let al = icon[a + 3] as f32 / 255.0;
                            (icon[a + k] as f32 * al + b as f32 * (1.0 - al)).round() as u8
                        };
                    }
                }
            }
            px
        };
        let z = 6;
        let (tw, th) = (44 * z, 44 * z);
        let (w, h) = (states.len() * tw, bars.len() * th);
        let mut strip = vec![0u8; w * h * 3];
        for (row, (bar, bg)) in bars.iter().enumerate() {
            for (col, s) in states.iter().enumerate() {
                write(&format!("tray-{}-{bar}.png", format!("{s:?}").to_lowercase()), 44, 44, &tile(*s, *bg, 1));
                let big = tile(*s, *bg, z);
                for y in 0..th {
                    let o = ((row * th + y) * w + col * tw) * 3;
                    strip[o..o + tw * 3].copy_from_slice(&big[y * tw * 3..(y + 1) * tw * 3]);
                }
            }
        }
        write("tray-strip-6x.png", w, h, &strip);
    }
    #[test]
    fn the_logo_is_the_difference_from_the_taskbar() {
        // A pixel in the kite top's middle: white on a black taskbar, black
        // on a white one.
        let at = (12 * 32 + 16) * 4;
        let dark = render(TrayState::Idle, 0.0, (0, 0, 0));
        assert_eq!(&dark[at..at + 4], &[255, 255, 255, 255]);
        let light = render(TrayState::Idle, 0.0, (255, 255, 255));
        assert_eq!(&light[at..at + 4], &[0, 0, 0, 255]);
        // Paused is the logo's outline: the kite top's middle is empty, its
        // edge is drawn.
        let paused = render(TrayState::Paused, 0.0, (0, 0, 0));
        assert_eq!(paused[at + 3], 0);
        assert!(paused.chunks(4).filter(|p| p[3] > 128).count() > 60);
        // Listening has coloured dots around the logo, none in the notch
        // under its kite top.
        let l = render(TrayState::Listening, 0.0, (0, 0, 0));
        let coloured = |p: &[u8]| p[3] > 0 && !(p[0] == p[1] && p[1] == p[2]);
        assert!(l.chunks(4).enumerate().any(|(i, p)| coloured(p) && { let (x, y) = (i % 32, i / 32); (x as i32 - 16).abs() > 10 || (y as i32 - 16).abs() > 10 }));
        for y in 17..23 {
            for x in 14..18 {
                let p = &l[(y * 32 + x) * 4..(y * 32 + x) * 4 + 4];
                assert!(!coloured(p), "({x}, {y}) {p:?}");
            }
        }
    }
}