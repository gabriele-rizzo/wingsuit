//! The tray icon and its menu.

use anyhow::Result;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub struct Tray {
    _icon: TrayIcon,
    open: MenuId,
    pause: MenuItem,
    quit: MenuId,
}

pub enum TrayAction {
    Open,
    TogglePause,
    Quit,
}

/// A white dot on transparent, like the agent cursor.
fn icon() -> Result<Icon> {
    let n = 32u32;
    let mut rgba = vec![0u8; (n * n * 4) as usize];
    for y in 0..n {
        for x in 0..n {
            let (dx, dy) = (x as f32 + 0.5 - 16.0, y as f32 + 0.5 - 16.0);
            let d = (dx * dx + dy * dy).sqrt();
            let a = ((11.0 - d) + 0.5).clamp(0.0, 1.0);
            let i = ((y * n + x) * 4) as usize;
            rgba[i..i + 4].copy_from_slice(&[255, 255, 255, (a * 255.0) as u8]);
        }
    }
    Ok(Icon::from_rgba(rgba, n, n)?)
}

impl Tray {
    pub fn new() -> Result<Self> {
        let menu = Menu::new();
        let open = MenuItem::new("Open Wingsuit", true, None);
        let pause = MenuItem::new("Pause listening", true, None);
        let quit = MenuItem::new("Quit Wingsuit", true, None);
        menu.append(&open)?;
        menu.append(&pause)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit)?;
        let icon = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("Wingsuit").with_icon(icon()?).build()?;
        Ok(Self { _icon: icon, open: open.id().clone(), pause, quit: quit.id().clone() })
    }

    pub fn set_paused(&self, paused: bool) {
        self.pause.set_text(if paused { "Resume listening" } else { "Pause listening" });
    }

    /// Pending menu clicks (double-clicking the icon opens the window).
    pub fn poll(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(e) = MenuEvent::receiver().try_recv() {
            if e.id == self.open {
                out.push(TrayAction::Open);
            } else if e.id == *self.pause.id() {
                out.push(TrayAction::TogglePause);
            } else if e.id == self.quit {
                out.push(TrayAction::Quit);
            }
        }
        while let Ok(e) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } = e {
                out.push(TrayAction::Open);
            }
        }
        out
    }
}
