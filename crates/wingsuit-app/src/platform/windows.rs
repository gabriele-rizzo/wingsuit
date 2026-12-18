//! Windows: wingsuit-windows, Win32 for the rest.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::time::{Duration, Instant};

pub use wingsuit_windows::{apps, caption, glow, stop};

/// CREATE_NO_WINDOW: no console flashing up from the desktop app.
const NO_WINDOW: u32 = 0x0800_0000;

/// What the UI calls things here.
pub mod words {
    pub const TRAY: &str = "tray";
    pub const COMPUTER: &str = "PC";
    /// Where the tray icon is.
    pub const TRAY_WHERE: &str = "at the bottom right";
    /// Something to say on the "Try it" step.
    pub const TRY_SAYING: &str = "\"open the start menu\" or \"press clear\" in Calculator";
    /// The back button's shortcut, as told to screen readers.
    pub const BACK_SHORTCUT: &str = "Alt+ArrowLeft";
    /// The Return key on a key cap.
    pub const RETURN: &str = "Enter";
}

/// The window's back and next buttons: Windows has no glass to put under
/// them, so the app draws them itself (`attach` is None).
pub mod nav {
    // (Never sent here: the app's own buttons handle their clicks.)
    #[allow(dead_code)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Press {
        Back,
        Next,
    }

    pub fn take_press() -> Option<Press> {
        None
    }

    pub struct Nav;

    impl Nav {
        pub fn attach(_window: &gpui_kit::Window) -> Option<Nav> {
            None
        }

        pub fn set(&self, _left: Option<&str>, _next: Option<(&str, Option<&str>, bool)>) {}

        pub fn send_test_input(&self, _what: &str) {}
    }
}

/// Tray icons are drawn in full colour (no template images on Windows).
pub const TEMPLATE_ICONS: bool = false;
/// Left click on the tray icon opens the window; the menu is on the right button.
pub const MENU_ON_LEFT_CLICK: bool = false;

/// First thing in `main`.
pub fn init() {}

/// The window was opened or brought back.
pub fn window_shown(_cx: &mut gpui_kit::App) {}

/// No quit shortcut on the tray menu's Quit.
pub fn quit_shortcut() -> Option<tray_icon::menu::accelerator::Accelerator> {
    None
}

/// No quit shortcut: Alt+F4 and Ctrl+W close the window and the tray keeps
/// running; the tray's Quit ends it.
pub fn bind_keys(cx: &mut gpui_kit::App, _quit: impl gpui_kit::Action + Clone, close: impl gpui_kit::Action + Clone) {
    cx.bind_keys([gpui_kit::KeyBinding::new("ctrl-w", close, None)]);
}

/// The window was closed (the app lives on in the tray).
pub fn window_hidden(_cx: &mut gpui_kit::App) {}

/// `claude` with these arguments, without a console window.
pub fn claude_command() -> std::process::Command {
    let mut c = std::process::Command::new("claude");
    c.creation_flags(NO_WINDOW);
    c
}

/// Opens a terminal running `claude auth login` (the user signs in there).
pub fn open_claude_login() {
    let _ = std::process::Command::new("cmd").args(["/c", "start", "Sign in to Claude", "cmd", "/k", "claude auth login"]).spawn();
}

/// Open a text file (the log) in the text editor.
pub fn open_file(path: &Path) {
    let _ = std::process::Command::new("notepad.exe").arg(path).creation_flags(NO_WINDOW).spawn();
}

/// Show a folder in Explorer.
pub fn open_folder(path: &Path) {
    let _ = std::process::Command::new("explorer.exe").arg(path).creation_flags(NO_WINDOW).spawn();
}

/// Record a shortcut: waits for keys to be pressed, returns the largest set
/// held at once after all are released (or after a timeout).
pub fn record_shortcut(timeout: Duration) -> Vec<u16> {
    use ::windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let start = Instant::now();
    let mut best: Vec<u16> = Vec::new();
    let mut seen_any = false;
    // Ignore keys already held when recording starts (e.g. the mouse button).
    std::thread::sleep(Duration::from_millis(200));
    while start.elapsed() < timeout {
        let held: Vec<u16> = (0x08u16..=0xFE)
            .filter(|vk| !matches!(vk, 0x10..=0x12)) // generic Shift/Ctrl/Alt: keep left/right ones
            .filter(|vk| unsafe { GetAsyncKeyState(*vk as i32) as u16 & 0x8000 != 0 })
            .collect();
        if !held.is_empty() {
            seen_any = true;
            if held.len() >= best.len() {
                best = held;
            }
        } else if seen_any {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    best
}

pub mod access {
    //! Windows asks for no permissions: nothing is ever missing (see the macOS twin).

    /// Required permissions that are off, by name.
    pub fn blocking() -> Vec<&'static str> {
        Vec::new()
    }

    /// Optional permissions that are off, by name.
    pub fn wanted() -> Vec<&'static str> {
        Vec::new()
    }
}

/// The taskbar's colour, sampled from the screen at its empty ends.
pub fn bar_color() -> (u8, u8, u8) {
    use ::windows::Win32::Foundation::RECT;
    use ::windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use ::windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect};
    unsafe {
        let Ok(tray) = FindWindowW(::windows::core::w!("Shell_TrayWnd"), None) else { return (32, 32, 32) };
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

pub mod instance {
    //! One Wingsuit at a time. Two would mean two tray icons, two microphone
    //! listeners and two agents acting on the same "Hey Wingsuit". A second
    //! launch (Start menu, double-click) asks the running one to open its window,
    //! then exits.

    use ::windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
    use ::windows::Win32::System::Threading::{CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject};
    use ::windows::core::w;

    /// Held by the running instance: the lock, and the event a second launch sets.
    pub struct Instance {
        _lock: HANDLE,
        open_requested: HANDLE,
    }

    // The handles are process-wide kernel objects, usable from any thread.
    unsafe impl Send for Instance {}
    unsafe impl Sync for Instance {}

    /// `Some` for the first instance; `None` if one is already running (it has
    /// been asked to show its window).
    pub fn claim() -> Option<Instance> {
        unsafe {
            let lock = CreateMutexW(None, true, w!("Local\\WingsuitApp")).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\WingsuitOpenWindow")) {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
                let _ = CloseHandle(lock);
                return None;
            }
            // Auto-reset: one wake-up per request.
            let open_requested = CreateEventW(None, false, false, w!("Local\\WingsuitOpenWindow")).ok()?;
            Some(Instance { _lock: lock, open_requested })
        }
    }

    impl Instance {
        /// Whether another launch asked for the window since the last call.
        pub fn open_requested(&self) -> bool {
            unsafe { WaitForSingleObject(self.open_requested, 0) == WAIT_OBJECT_0 }
        }
    }
}
