//! The tray icon and its menu.
//!
//! The icon shows what Wingsuit is doing: a dot when idle, the glow's
//! iridescent halftone coming in from the icon's edges while it listens
//! (livelier while it works), a hollow ring when paused, amber when something
//! is wrong. The dot is drawn in "difference" colour against the taskbar
//! (sampled from the screen), so it reads on dark, light and accent-coloured
//! taskbars. Left click opens the window; right click the menu, whose first
//! line says what's going on.

use std::time::Instant;

use anyhow::Result;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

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

/// The icon for `state` at time `t`, against a taskbar of colour `bg`.
pub fn render(state: TrayState, t: f32, bg: (u8, u8, u8)) -> Vec<u8> {
    const N: usize = 32;
    let mut rgba = vec![0u8; N * N * 4];
    let c = N as f32 / 2.0;
    // Difference: white minus the taskbar.
    let diff = (255.0 - bg.0 as f32, 255.0 - bg.1 as f32, 255.0 - bg.2 as f32);
    // Halftone ring from the edges (listening, working).
    if matches!(state, TrayState::Listening | TrayState::Working) {
        let working = state == TrayState::Working;
        let cell = 2.4f32;
        let cells = (N as f32 / cell).ceil() as i32;
        for gy in 0..cells {
            for gx in 0..cells {
                let (px, py) = ((gx as f32 + 0.5) * cell, (gy as f32 + 0.5) * cell);
                let (dx, dy) = (px - c, py - c);
                let d = (dx * dx + dy * dy).sqrt();
                if !(10.0..=14.0).contains(&d) {
                    continue;
                }
                let angle = dy.atan2(dx) / std::f32::consts::TAU;
                // A tight halo just outside the dot.
                let halo = (-((d - 11.3) / 1.4).powi(2)).exp();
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
    // The centre dot.
    let (col, r, ring) = match state {
        TrayState::Error => ((251.0, 191.0, 36.0), 9.0, false),
        TrayState::Paused => (diff, 8.5, true),
        TrayState::Listening | TrayState::Working => (diff, 8.5, false),
        TrayState::Idle => (diff, 9.0, false),
    };
    for y in 0..N {
        for x in 0..N {
            let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
            let mut a = (r - d + 0.5).clamp(0.0, 1.0);
            if ring {
                a *= (d - (r - 2.0) + 0.5).clamp(0.0, 1.0);
                a *= 0.8;
            }
            over(&mut rgba, (y * N + x) * 4, col, a);
        }
    }
    rgba
}

/// The taskbar's colour, sampled from the screen at its empty ends.
fn taskbar_color() -> (u8, u8, u8) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect};
    unsafe {
        let Ok(tray) = FindWindowW(windows::core::w!("Shell_TrayWnd"), None) else { return (32, 32, 32) };
        let mut r = RECT::default();
        if GetWindowRect(tray, &mut r).is_err() {
            return (32, 32, 32);
        }
        let dc = GetDC(None);
        let mid = (r.top + r.bottom) / 2;
        let mut sum = (0u32, 0u32, 0u32);
        let mut n = 0u32;
        // The far right (show-desktop sliver) and a few px in from the left.
        for (x, y) in [(r.right - 2, mid), (r.right - 2, r.top + 3), (r.left + 3, r.bottom - 3)] {
            let c = GetPixel(dc, x, y).0;
            if c == 0xFFFF_FFFF {
                continue;
            }
            sum.0 += c & 0xFF;
            sum.1 += (c >> 8) & 0xFF;
            sum.2 += (c >> 16) & 0xFF;
            n += 1;
        }
        ReleaseDC(None, dc);
        if n == 0 {
            return (32, 32, 32);
        }
        ((sum.0 / n) as u8, (sum.1 / n) as u8, (sum.2 / n) as u8)
    }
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
        let taskbar = taskbar_color();
        let first = Icon::from_rgba(render(TrayState::Idle, 0.0, taskbar), 32, 32)?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // Left click opens the window; the menu is on the right button.
            .with_menu_on_left_click(false)
            .with_tooltip("Wingsuit")
            .with_icon(first)
            .build()?;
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
            self.taskbar = taskbar_color();
            self.taskbar_checked = Some(Instant::now());
        }
        let t = self.start.elapsed().as_secs_f32();
        let animated = matches!(state, TrayState::Listening | TrayState::Working);
        let frame = if animated { (t * 8.0) as u32 } else { 0 };
        let key = (state, self.taskbar, frame);
        if self.shown != Some(key) {
            if let Ok(icon) = Icon::from_rgba(render(state, t, self.taskbar), 32, 32) {
                let _ = self.icon.set_icon(Some(icon));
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
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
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
    /// writes every state on a dark and a light taskbar as one BMP strip (8x).
    #[test]
    #[ignore]
    fn dump_icons() {
        let dir = std::path::PathBuf::from(std::env::var("WINGSUIT_ICON_DIR").expect("WINGSUIT_ICON_DIR"));
        let states = [TrayState::Idle, TrayState::Listening, TrayState::Working, TrayState::Paused, TrayState::Error];
        let (z, n) = (8usize, 32usize);
        let (w, h) = (states.len() * n * z, 2 * n * z);
        let mut px = vec![0u8; w * h * 3];
        for (row, bg) in [(0usize, (32u8, 32u8, 36u8)), (1, (238, 238, 240))] {
            for (col, s) in states.iter().enumerate() {
                let icon = render(*s, 0.4, bg);
                for y in 0..n * z {
                    for x in 0..n * z {
                        let i = ((y / z) * n + x / z) * 4;
                        let a = icon[i + 3] as f32 / 255.0;
                        let mix = |c: u8, b: u8| (c as f32 * a + b as f32 * (1.0 - a)) as u8;
                        let (ox, oy) = (col * n * z + x, row * n * z + y);
                        let o = ((h - 1 - oy) * w + ox) * 3;
                        px[o] = mix(icon[i + 2], bg.2);
                        px[o + 1] = mix(icon[i + 1], bg.1);
                        px[o + 2] = mix(icon[i], bg.0);
                    }
                }
            }
        }
        let mut f = Vec::new();
        let size = 54 + px.len() as u32;
        f.extend_from_slice(b"BM");
        f.extend_from_slice(&size.to_le_bytes());
        f.extend_from_slice(&[0; 4]);
        f.extend_from_slice(&54u32.to_le_bytes());
        f.extend_from_slice(&40u32.to_le_bytes());
        f.extend_from_slice(&(w as i32).to_le_bytes());
        f.extend_from_slice(&(h as i32).to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&24u16.to_le_bytes());
        f.extend_from_slice(&[0; 24]);
        f.extend_from_slice(&px);
        std::fs::write(dir.join("tray-icons.bmp"), f).unwrap();
    }

    #[test]
    fn the_dot_is_the_difference_from_the_taskbar() {
        // Centre pixel: white on a black taskbar, black on a white one.
        let at = |_: &[u8]| (16 * 32 + 16) * 4;
        let dark = render(TrayState::Idle, 0.0, (0, 0, 0));
        assert_eq!(&dark[at(&dark)..at(&dark) + 4], &[255, 255, 255, 255]);
        let light = render(TrayState::Idle, 0.0, (255, 255, 255));
        assert_eq!(&light[at(&light)..at(&light) + 4], &[0, 0, 0, 255]);
        // Paused is a ring: its centre is empty.
        let paused = render(TrayState::Paused, 0.0, (0, 0, 0));
        assert_eq!(paused[at(&paused) + 3], 0);
        // Listening has coloured dots near the edge.
        let l = render(TrayState::Listening, 0.0, (0, 0, 0));
        assert!(l.chunks(4).enumerate().any(|(i, p)| p[3] > 0 && { let (x, y) = (i % 32, i / 32); (x as i32 - 16).abs() > 10 || (y as i32 - 16).abs() > 10 }));
    }
}