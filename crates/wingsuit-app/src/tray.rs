//! The tray icon (macOS: menu-bar item) and its menu.
//!
//! The icon is the logo in one of four states: ready (the logo), listening
//! (a dot at its top right; also while it works), paused (the logo at 45%)
//! and error. On macOS every state is a one-colour template image the system
//! tints for light and dark menu bars, the error a small "!" where the dot
//! goes; on Windows the logo is white (dark on a light taskbar, sampled from
//! the screen) with a coloured dot: mint listening, rose error. Left click
//! opens the window; right click the menu, whose first line says what's
//! going on.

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
    quit: MenuId,
    shown: Option<(TrayState, (u8, u8, u8))>,
    text: String,
    taskbar: (u8, u8, u8),
    taskbar_checked: Option<Instant>,
}

// ---- drawing ------------------------------------------------------------------

/// Listening's dot (Windows).
const MINT: (f32, f32, f32) = (158.0, 230.0, 201.0);
/// The error's dot (Windows).
const ROSE: (f32, f32, f32) = (244.0, 163.0, 163.0);
/// The logo on a light taskbar.
const INK: (f32, f32, f32) = (28.0, 28.0, 28.0);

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

/// The icon's side in pixels: an 18 pt menu-bar image at 2x on macOS, the
/// 32 px of a 200% tray on Windows.
pub const N: usize = if cfg!(target_os = "macos") { 36 } else { 32 };

/// How the icon is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Style {
    /// macOS: black on transparent; the system tints it.
    Template,
    /// Windows: the logo light or dark for a taskbar of this colour, with
    /// coloured dots.
    Color((u8, u8, u8)),
}

/// Coverage (0..1) on the `N` x `N` canvas, laid out on an 18-unit grid
/// as in design/export/tray: the logo 15 units tall in the middle, the dot
/// (r 2.5) at (15, 3.5).
struct Marks {
    logo: Vec<f32>,
    dot: Vec<f32>,
    /// The error's "!" in the dot's place (macOS).
    bang: Vec<f32>,
}

fn marks() -> &'static Marks {
    static MARKS: std::sync::OnceLock<Marks> = std::sync::OnceLock::new();
    MARKS.get_or_init(|| {
        let k = N as f32 / 18.0;
        let logo = crate::logo::coverage(N, N, 9.0 * k, 9.0 * k, 15.0 * k);
        // 4 x 4 samples per pixel.
        let shape = |inside: &dyn Fn(f32, f32) -> bool| -> Vec<f32> {
            (0..N * N)
                .map(|i| {
                    let (x, y) = ((i % N) as f32, (i / N) as f32);
                    let mut hit = 0;
                    for sy in 0..4 {
                        for sx in 0..4 {
                            let (ux, uy) = ((x + (sx as f32 + 0.5) / 4.0) / k, (y + (sy as f32 + 0.5) / 4.0) / k);
                            hit += inside(ux, uy) as u32;
                        }
                    }
                    hit as f32 / 16.0
                })
                .collect()
        };
        let dot = shape(&|x, y| (x - 15.0).powi(2) + (y - 3.5).powi(2) <= 2.5f32.powi(2));
        // A bold "!" 5 units tall standing on the dot's baseline (y 7): a
        // stem narrowing downwards and a square point.
        let bang = shape(&|x, y| {
            let stem = (1.9..=5.3).contains(&y) && (x - 15.0).abs() <= 0.62 - 0.14 * (y - 1.9) / 3.4;
            let point = (6.0..=7.1).contains(&y) && (x - 15.0).abs() <= 0.55;
            stem || point
        });
        Marks { logo, dot, bang }
    })
}

/// The icon for `state`, `N` x `N` straight RGBA.
pub fn render(state: TrayState, style: Style) -> Vec<u8> {
    let m = marks();
    let mut rgba = vec![0u8; N * N * 4];
    let logo = match style {
        Style::Template => (0.0, 0.0, 0.0),
        // Light on a dark taskbar, dark on a light one.
        Style::Color(bg) if 0.299 * bg.0 as f32 + 0.587 * bg.1 as f32 + 0.114 * bg.2 as f32 > 150.0 => INK,
        Style::Color(_) => (255.0, 255.0, 255.0),
    };
    let fade = if state == TrayState::Paused { 0.45 } else { 1.0 };
    for (i, a) in m.logo.iter().enumerate() {
        over(&mut rgba, i * 4, logo, a * fade);
    }
    let badge = match (state, style) {
        (TrayState::Listening | TrayState::Working, Style::Template) => Some((&m.dot, logo)),
        (TrayState::Listening | TrayState::Working, Style::Color(_)) => Some((&m.dot, MINT)),
        (TrayState::Error, Style::Template) => Some((&m.bang, logo)),
        (TrayState::Error, Style::Color(_)) => Some((&m.dot, ROSE)),
        _ => None,
    };
    if let Some((mark, c)) = badge {
        for (i, a) in mark.iter().enumerate() {
            over(&mut rgba, i * 4, c, *a);
        }
    }
    rgba
}

/// How icons are drawn here, against a bar of colour `bar`.
fn style(bar: (u8, u8, u8)) -> Style {
    if platform::TEMPLATE_ICONS { Style::Template } else { Style::Color(bar) }
}

/// The icon for `state` as it's handed to the system.
fn icon(state: TrayState, bar: (u8, u8, u8)) -> Result<Icon> {
    Ok(Icon::from_rgba(render(state, style(bar)), N as u32, N as u32)?)
}

/// Show `icon` on the tray, as a template image where that applies.
fn set_icon(tray: &TrayIcon, icon: Icon) {
    #[cfg(target_os = "macos")]
    if platform::TEMPLATE_ICONS {
        let _ = tray.set_icon_templated(Some(icon));
        return;
    }
    let _ = tray.set_icon(Some(icon));
}

// ---- the tray -------------------------------------------------------------------

impl Tray {
    pub fn new(toggles: Toggles) -> Result<Self> {
        let menu = Menu::new();
        let status = MenuItem::new("Starting…", false, None);
        let open = MenuItem::new("Open", true, None);
        let pause = MenuItem::new("Pause listening", true, None);
        let stop = MenuItem::new("Stop current task", false, None);
        let wake = CheckMenuItem::new("Listen for \"Hey Wingsuit\"", true, toggles.wake_word, None);
        let cursor = CheckMenuItem::new("Show the agent cursor", true, toggles.agent_cursor, None);
        let confirm = CheckMenuItem::new("Ask before risky clicks", true, toggles.confirm_risky, None);
        let quit = MenuItem::new("Quit", true, platform::quit_shortcut());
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
        menu.append(&quit)?;
        let taskbar = platform::bar_color();
        let first = icon(TrayState::Idle, taskbar)?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // Windows: left click opens the window, the menu is on the right
            // button. macOS: both open the menu, like every menu-bar item.
            .with_menu_on_left_click(platform::MENU_ON_LEFT_CLICK)
            .with_tooltip("Wingsuit")
            .with_icon(first)
            .build()?;
        // (macOS) As a template image.
        set_icon(&icon, self::icon(TrayState::Idle, taskbar)?);
        Ok(Self {
            icon,
            status,
            open: open.id().clone(),
            pause,
            stop,
            wake,
            cursor,
            confirm,
            quit: quit.id().clone(),
            shown: None,
            text: String::new(),
            taskbar,
            taskbar_checked: Some(Instant::now()),
        })
    }

    /// Show `state` and the status line `text` (cheap when nothing changed).
    pub fn update(&mut self, state: TrayState, text: &str, toggles: Toggles) {
        if self.taskbar_checked.is_none_or(|t| t.elapsed().as_secs() >= 2) {
            self.taskbar = platform::bar_color();
            self.taskbar_checked = Some(Instant::now());
        }
        let key = (state, self.taskbar);
        if self.shown != Some(key) {
            if let Ok(i) = icon(state, self.taskbar) {
                set_icon(&self.icon, i);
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
    /// writes every state as a template (on a light menu bar) and in colour
    /// (on a dark and a light taskbar), 6x, in one strip: `tray-strip-6x.png`.
    #[test]
    #[ignore]
    fn dump_icons() {
        let dir = std::path::PathBuf::from(std::env::var("WINGSUIT_ICON_DIR").expect("WINGSUIT_ICON_DIR"));
        let states = [TrayState::Idle, TrayState::Listening, TrayState::Paused, TrayState::Error];
        let rows = [(Style::Template, (230u8, 230u8, 228u8)), (Style::Color((32, 32, 32)), (32, 32, 32)), (Style::Color((238, 238, 238)), (238, 238, 238))];
        let (z, pad) = (6, 6);
        let t = N + 2 * pad;
        let (w, h) = (states.len() * t * z, rows.len() * t * z);
        let mut px = vec![0u8; w * h * 3];
        for (r, (style, bg)) in rows.iter().enumerate() {
            for (c, s) in states.iter().enumerate() {
                let icon = render(*s, *style);
                for y in 0..t * z {
                    for x in 0..t * z {
                        let (ix, iy) = ((x / z) as i32 - pad as i32, (y / z) as i32 - pad as i32);
                        let o = ((r * t * z + y) * w + c * t * z + x) * 3;
                        for (k, b) in [bg.0, bg.1, bg.2].into_iter().enumerate() {
                            px[o + k] = if (0..N as i32).contains(&ix) && (0..N as i32).contains(&iy) {
                                let a = (iy as usize * N + ix as usize) * 4;
                                let al = icon[a + 3] as f32 / 255.0;
                                (icon[a + k] as f32 * al + b as f32 * (1.0 - al)).round() as u8
                            } else {
                                b
                            };
                        }
                    }
                }
            }
        }
        let file = std::fs::File::create(dir.join("tray-strip-6x.png")).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.write_header().unwrap().write_image_data(&px).unwrap();
    }

    #[test]
    fn the_four_states() {
        let k = N as f32 / 18.0;
        let at = |icon: &[u8], x: f32, y: f32| {
            let i = ((y * k) as usize * N + (x * k) as usize) * 4;
            [icon[i], icon[i + 1], icon[i + 2], icon[i + 3]]
        };
        // The kite top's middle (9, 5) and where the dot goes (16, 2.5).
        let ready = render(TrayState::Idle, Style::Template);
        assert_eq!(at(&ready, 9.0, 5.0), [0, 0, 0, 255]);
        assert_eq!(at(&ready, 16.0, 2.5)[3], 0);
        let listening = render(TrayState::Listening, Style::Template);
        assert_eq!(at(&listening, 16.0, 2.5), [0, 0, 0, 255]);
        // Paused: the logo at 45%.
        let paused = render(TrayState::Paused, Style::Template);
        assert_eq!(at(&paused, 9.0, 5.0)[3], 115);
        // Error (template): the "!" stem, not a dot beside it.
        let error = render(TrayState::Error, Style::Template);
        assert_eq!(at(&error, 15.0, 3.0)[3], 255);
        assert_eq!(at(&error, 16.6, 2.5)[3], 0);
        // Colour: white on a dark taskbar, dark on a light one, mint and
        // rose dots.
        let dark = Style::Color((32, 32, 32));
        assert_eq!(at(&render(TrayState::Idle, dark), 9.0, 5.0), [255, 255, 255, 255]);
        assert_eq!(at(&render(TrayState::Idle, Style::Color((240, 240, 240))), 9.0, 5.0), [28, 28, 28, 255]);
        assert_eq!(at(&render(TrayState::Listening, dark), 16.0, 2.5), [158, 230, 201, 255]);
        assert_eq!(at(&render(TrayState::Error, dark), 16.0, 2.5), [244, 163, 163, 255]);
        // Working looks like listening.
        assert_eq!(render(TrayState::Working, dark), render(TrayState::Listening, dark));
    }
}
